//! Email API (RR-0088): `/api/email/send|reply|inbox|search|log`, request
//! and response field names IDENTICAL to the Python handlers (the CLAUDE.md
//! email contract: to/subject/body/from/cc; message_id for replies;
//! X-Amux-Session attribution recorded in the send-audit ledger,
//! AMUX-1897).
//!
//! Scope note (honest deviation, named): the Python handlers fall back to
//! Mail.app/AppleScript for accounts without a Gmail token. That path is
//! deliberately NOT ported — this server answers 501 with the way out
//! (connect the account) instead of silently doing nothing. Everything on
//! the Gmail-API path is ported: validation messages, the new-thread guard
//! (AMUX-1739), signature handling, threading proof fields, the send-audit
//! ledger, and the AMUX-1886 inbox window semantics.
//!
//! Every real Gmail outcome feeds the IntegrationRegistry (RR-0073): a
//! successful call proves `email: available`; an auth-shaped failure
//! (invalid_grant / not_connected) proves `unavailable`; anything else is
//! `degraded`. That is the "state from real outcomes, not token files"
//! contract.

use super::AppState;
use crate::integrations::email::{email_log, read_email_log, Attachment, GmailClient, OUR_DOMAINS};
use crate::integrations::{self, IntegrationRegistry, IntegrationState};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use base64::Engine as _;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

/// Handler context: the Gmail client (mockable transport) + the registry
/// its outcomes feed.
pub struct EmailCtx {
    pub client: Arc<GmailClient>,
    pub registry: Arc<IntegrationRegistry>,
    /// Where a send that carries out a CRM touch marks it done (crm_email.rs).
    /// None falls back to the store the router installed.
    pub crm_store: Option<crate::db::SharedStore>,
}

pub fn routes() -> Router<AppState> {
    routes_with(Arc::new(EmailCtx {
        crm_store: None,
        client: Arc::new(GmailClient::new_default()),
        registry: integrations::global_registry().clone(),
    }))
}

/// The router's email routes, with the store a CRM-touch send marks done in.
pub fn routes_for(store: crate::db::SharedStore) -> Router<AppState> {
    routes_with(Arc::new(EmailCtx {
        crm_store: Some(store),
        client: Arc::new(GmailClient::new_default()),
        registry: integrations::global_registry().clone(),
    }))
}

pub fn routes_with(ctx: Arc<EmailCtx>) -> Router<AppState> {
    Router::new()
        .route("/send", post(send))
        .route("/reply", post(reply))
        .route("/inbox", get(inbox))
        .route("/message/{id}", get(message))
        .route(
            "/message/{id}/attachments/{attachment_id}",
            get(message_attachment),
        )
        // The same download with both ids in the query, for a Message-ID that
        // carries a "/" and for the spelling a worker guesses first.
        .route("/attachment", get(attachment_by_query))
        .route("/search", get(search))
        // A worker that reads mail now carries outside words: its actions in
        // the owner's Mac apps wait for an approval (computer_mac.rs).
        .route_layer(axum::middleware::from_fn(super::computer_mac::note_email_read))
        .route("/log", get(send_log))
        // AMUX-3510: the human approval half of the external-send gate.
        .route("/approve/{id}", post(approve_route))
        .route("/reject/{id}", post(reject))
        .route("/approvals", get(list_approvals))
        // The lane that queued a held draft fixes its body before approval.
        .route("/approvals/{id}/edit", post(edit_approval))
        // The lane that parked a held draft takes it back (owner rule, 2026-12-09).
        .route("/approvals/{id}/withdraw", post(withdraw_approval))
        // One held draft's attachment, for the approver's preview: the list
        // names each file and never carries its bytes.
        .route("/approvals/{id}/attachments/{index}", get(approval_attachment))
        // AF-540: the READ-ONLY half. `fate()` has always said the right thing —
        // including "this approval EXPIRED unreleased (1h TTL)" — and was
        // reachable ONLY as the error body of POST /approve/{id}, a mutation a
        // worker is forbidden to make (creator-cannot-approve). So the one
        // caller that needs the diagnosis could not ask for it without
        // attempting something it is not allowed to do, and gtm/engine ended up
        // reconstructing the answer from /approvals + /search?mailbox=sent
        // (c06b5b8f91) — duplicating logic amux already had correct.
        .route("/approval/{id}", get(approval_fate))
        // AF-1812: the plural every other approval route uses. A worker asked
        // GET /approvals/<id>, got the 404, read each field as null, and told
        // the owner a send he had approved and that was delivered at 15:43Z
        // was still waiting on him.
        .route("/approvals/{id}", get(approval_fate))
        // AMUX-3998: the ranked inbox + owner themes, nested here so they get the
        // same EmailCtx rather than opening a second client.
        .merge(super::email_intel::nested_routes())
        // A path that is not here names the ones that are (NetSuite worker,
        // 2026-10-26: "no way to fetch an email attachment, the endpoint
        // returns 404", when the route existed under another path).
        .route("/{*rest}", axum::routing::any(email_route_not_found))
        .layer(Extension(ctx))
}

async fn email_route_not_found(axum::extract::OriginalUri(uri): axum::extract::OriginalUri) -> Response {
    tracing::info!(path = %uri.path(), verdict = "email_route_not_found", "an /api/email path that does not exist was asked for");
    err(StatusCode::NOT_FOUND, json!({
        "error": format!("no email route {}", uri.path()),
        "routes": [
            "GET /api/email/inbox?count=&days=&account=",
            "GET /api/email/search?q=&days=&limit=&account=&mailbox=",
            "GET /api/email/message/{message_id} (its attachments list carries each attachment_id)",
            "GET /api/email/message/{message_id}/attachments/{attachment_id}?filename=&content_type=",
            "GET /api/email/attachment?message_id=&attachment_id=&filename=&content_type= (the same, ids in the query)",
            "POST /api/email/send", "POST /api/email/reply", "GET /api/email/log",
        ],
    }))
}

/// GET /api/email/attachment?message_id=&attachment_id= — [`message_attachment`]
/// with both ids in the query.
async fn attachment_by_query(
    ctx: Extension<Arc<EmailCtx>>,
    Query(mut qs): Query<HashMap<String, String>>,
) -> Response {
    let id = qs.remove("message_id").or_else(|| qs.remove("id")).unwrap_or_default();
    let att = qs.remove("attachment_id").unwrap_or_default();
    if id.trim().is_empty() || att.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({"error": "message_id and attachment_id are required",
            "hint": "GET /api/email/message/{message_id} lists the message's attachments with their attachment_id"}));
    }
    message_attachment(ctx, Path((id, att)), Query(qs)).await
}

// ---- shared helpers -------------------------------------------------------

fn err(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

/// The OAuth error CODE carried inside a token-refresh failure, or `None`.
///
/// The message shape is `token refresh failed (400): {"error":"invalid_grant",...}`,
/// so the code is inside an embedded JSON body — `connectors::delegation_refusal`
/// splits on the LEADING token and would never see it. Parsing the JSON rather
/// than searching the string for "invalid_grant" is deliberate: a genuine
/// upstream fault whose body merely MENTIONS a refusal code must stay a 502, and
/// substring matching cannot tell those apart.
fn oauth_refusal_code(e: &str) -> Option<String> {
    let start = e.find('{')?;
    let v: Value = serde_json::from_str(e.get(start..)?).ok()?;
    let code = v.get("error")?.as_str()?.trim().to_string();
    (!code.is_empty()).then_some(code)
}

/// A dead credential is amux DECLINING, not amux FAILING (AMUX-3809).
///
/// `GET /api/email/inbox` answered 502 with
/// `invalid_grant: Token has been expired or revoked` — a revoked Google refresh
/// token. Nothing in amux is broken: the account needs re-consent. A 502 says
/// the opposite, and it says it to the 5xx detector too, which is why this
/// arrived as an automated fault card.
///
/// Same fix as AMUX-3738 shipped for `/api/connectors` this morning, one path
/// over, and it REUSES that module's refusal list rather than restating it —
/// two spellings of "which OAuth codes are refusals" would drift, and this file
/// spent today watching exactly that happen elsewhere.
fn email_err(e: &str) -> Response {
    email_err_with(e, json!({}))
}

/// [`email_err`] with caller-supplied fields merged into the body — the approval
/// path must keep its `approval_id` so a caller can retry the same approval.
fn email_err_with(e: &str, extra: Value) -> Response {
    let merge = |mut base: Value| -> Value {
        if let (Some(b), Some(x)) = (base.as_object_mut(), extra.as_object()) {
            for (k, v) in x {
                b.insert(k.clone(), v.clone());
            }
        }
        base
    };
    if let Some(code) = oauth_refusal_code(e) {
        if crate::api::connectors::delegation_refusal(&code) {
            return err(
                StatusCode::FORBIDDEN,
                merge(json!({
                    "error": e,
                    "needs_auth": true,
                    "oauth_error": code,
                    "fix": "re-consent the account: GET /api/gmail/auth?account=<email>, open the \
                            URL, approve. If the SAME account cycles back within ~8 days the \
                            consent screen is still in Testing mode and its refresh tokens \
                            hard-expire after 7 — publish the OAuth app to Production (AMUX-3747).",
                })),
            );
        }
    }
    // A QUOTA REFUSAL IS UPSTREAM DECLINING, NOT AMUX FAILING (AMUX-4833).
    // Exactly the AMUX-3809 reasoning one step over: that card changed a dead
    // credential from 502 to 403 because "nothing in amux is broken". Nothing
    // is broken here either — Gmail applied a per-minute quota and said so.
    //
    // The 502 was not only wrong to the caller, it was wrong to the 5xx
    // detector, which is how this arrived as an automated fault card at all.
    // 429 is the status that says "come back", and Retry-After says when: the
    // exceeded quota is per MINUTE (quota_limit defaultPerMinutePerUser,
    // window_start_time in the body), so the window turns over within 60s.
    //
    // REUSES integrations::email's predicate rather than restating it. This
    // file's own OAuth comment says two spellings of "which codes are refusals"
    // would drift, and that warning applies to quota codes identically.
    if let Some(start) = e.find('{') {
        if let Ok(body) = serde_json::from_str::<Value>(&e[start..]) {
            let status = if e.contains("gmail api 429") {
                429
            } else {
                403
            };
            if crate::integrations::email::GmailClient::gmail_rate_limited(status, &body) {
                let mut r = err(
                    StatusCode::TOO_MANY_REQUESTS,
                    merge(json!({
                        "error": e,
                        "rate_limited": true,
                        "fix": "Gmail applied a per-minute quota to this project, so the call \
                                was declined rather than failing. Retry after the window turns \
                                over. If it is sustained, the caller is issuing too many \
                                Gmail requests per minute: check for a batch fallback expanding \
                                one call into many single fetches (AMUX-4780).",
                    })),
                );
                r.headers_mut().insert(
                    axum::http::header::RETRY_AFTER,
                    axum::http::HeaderValue::from_static("60"),
                );
                return r;
            }
        }
    }
    err(StatusCode::BAD_GATEWAY, merge(json!({ "error": e })))
}

/// Python `_hdr_worker`: X-Amux-Worker is canonical, X-Amux-Session still
/// works. `None` (not "") when unattributed so the ledger's `session` field
/// round-trips as Python's `null`.
pub(crate) fn hdr_worker(headers: &HeaderMap) -> Option<String> {
    for name in ["x-amux-worker", "x-amux-session"] {
        if let Some(v) = headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
        {
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// The worker a request comes from, or `None` when a person sent it. The member
/// middleware (`org::local_member_identity`) stamps a signed-in member's own
/// requests with `x-amux-session: member:<email>`, and strips inbound copies of
/// the marker that proves it. `hdr_worker` read that stamp as a lane, so every
/// member's Approve was refused as a worker approving itself, and every email a
/// member wrote from the dashboard was held for approval (sandbox, 2026-11-12).
/// Only the server-verified member's own actor counts: a lane that sends
/// `member:<someone>` without the marker is still a lane.
/// The lane an email request is held to when it names none (AMUX-3510
/// fail-closed, 2026-11-19).
pub(crate) const UNATTRIBUTED_LANE: &str = "unattributed";

/// FAIL CLOSED: a send or reply with no worker header that does not prove it
/// is the owner (the dashboard's UI token, or a verified member) is held as
/// the lane "unattributed", not waved through as a person. On 2026-11-19 the
/// isolated worker `random` (no AMUX_SESSION, so an empty X-Amux-Session)
/// sent to an outside list at once: an empty header read as the owner, and
/// the external-send gate only runs for a lane.
fn held_unless_owner(state: &AppState, mut headers: HeaderMap) -> HeaderMap {
    if hdr_worker(&headers).is_none() && !crate::api::session_verbs::owner_ui_proof(state, &headers) {
        tracing::warn!(measured = true, n_considered = 1, verdict = "email_unattributed_caller_held",
            "an email request named no worker and carried no owner proof; it is treated as lane `unattributed`");
        headers.insert("x-amux-session", axum::http::HeaderValue::from_static(UNATTRIBUTED_LANE));
    }
    headers
}

pub(crate) fn hdr_lane(headers: &HeaderMap) -> Option<String> {
    let caller = hdr_worker(headers)?;
    (super::org::local_member_actor(headers) != Some(caller.as_str())).then_some(caller)
}

/// Which Gmail accounts this lane is scoped to, or `None` for "unrestricted"
/// (AMUX-3103).
///
/// Resolved through `scoped_setting_in`, so `AMUX_GMAIL_ACCOUNTS` obeys the same
/// global -> group -> worker precedence as every other scoped setting: set it once
/// on the `mixpeek` group, override it on one worker, and the worker wins. That
/// is the whole connector-scoping mechanism — a connector is a composition of
/// env + scope, not a new subsystem (docs/design/connectors.md).
///
/// ABSENT MEANS UNRESTRICTED, deliberately. A connector that denied by default
/// would break every lane that sends mail today the moment this shipped, and a
/// guard that has to be rolled out atomically with its policy is a guard people
/// disable. Presence of configuration is the switch, per the single-codebase
/// rule — no build flag, no IS_SCOPED branch.
fn gmail_scope_allowed(home: &std::path::Path, lane: &str) -> Option<Vec<String>> {
    let raw = crate::api::session_verbs::scoped_setting_in(home, lane, "AMUX_GMAIL_ACCOUNTS")?;
    let list: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().trim_matches('"').to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    (!list.is_empty()).then_some(list)
}

/// The UNHAPPY PATH the owner named as the acceptance test: a lane asking to send as
/// an account it is not scoped to must be DENIED, and told what it may use.
///
/// Returns the refusal body, or `None` to allow. Also resolves the empty-`from`
/// case: an unscoped lane keeps the historical default, a scoped lane defaults to
/// its FIRST allowed account rather than to a global default it may not hold —
/// otherwise "scoped to the personal account" would still send as owner@ whenever
/// `from` was omitted, which is the same bug wearing a default.
fn gmail_scope_check(
    home: &std::path::Path,
    lane: &str,
    from: &str,
) -> Result<Option<String>, Value> {
    let Some(allowed) = gmail_scope_allowed(home, lane) else {
        return Ok(None); // unrestricted: caller's `from` stands
    };
    if from.is_empty() {
        return Ok(Some(allowed[0].clone()));
    }
    if allowed.iter().any(|a| a.eq_ignore_ascii_case(from)) {
        return Ok(None);
    }
    Err(json!({
        "error": format!(
            "worker '{lane}' is not scoped to send as {from} — allowed: {}",
            allowed.join(", ")
        ),
        "blocked": "connector_scope",
        "connector": "gmail",
        "worker": lane,
        "requested": from,
        "allowed": allowed,
        "how_to_change": "set AMUX_GMAIL_ACCOUNTS at global/group/worker scope (worker wins)",
    }))
}

fn body_str(body: &Value, k: &str) -> String {
    body.get(k)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

/// A MIME content type from a filename extension; octet-stream when unknown.
pub(crate) fn guess_content_type(name: &str) -> &'static str {
    match name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_lowercase()
        .as_str()
    {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "csv" => "text/csv",
        "txt" | "log" | "md" => "text/plain",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "xls" => "application/vnd.ms-excel",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

/// Parse the request body's optional `attachments` array (AMUX-3357). Each entry
/// is either `{"path": "..."}` (read from disk; filename is the basename,
/// content_type inferred from the extension unless given) or
/// `{"filename": "...", "content_base64": "...", "content_type": "..."}`. Caps
/// the total at Gmail's 25MB. Returns a 400-worthy message on any bad entry.
fn parse_attachments(body: &Value) -> Result<Vec<Attachment>, String> {
    let Some(v) = body.get("attachments") else {
        return Ok(vec![]);
    };
    if v.is_null() {
        return Ok(vec![]);
    }
    let arr = v.as_array().ok_or("attachments must be an array")?;
    const MAX_TOTAL: usize = 25 * 1024 * 1024;
    let mut out = Vec::new();
    let mut total = 0usize;
    for (i, a) in arr.iter().enumerate() {
        let (filename, ct_opt, data) = if let Some(path) = a.get("path").and_then(Value::as_str) {
            let p = std::path::Path::new(path);
            let data = std::fs::read(p).map_err(|e| format!("attachment {i}: read {path}: {e}"))?;
            let fname = p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "attachment".into());
            (
                fname,
                a.get("content_type")
                    .and_then(Value::as_str)
                    .map(String::from),
                data,
            )
        } else if let Some(b64) = a.get("content_base64").and_then(Value::as_str) {
            let data = base64::engine::general_purpose::STANDARD
                .decode(b64.trim())
                .map_err(|e| format!("attachment {i}: invalid base64: {e}"))?;
            let fname = a
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("attachment")
                .to_string();
            (
                fname,
                a.get("content_type")
                    .and_then(Value::as_str)
                    .map(String::from),
                data,
            )
        } else {
            return Err(format!(
                "attachment {i}: needs a 'path' or 'content_base64'"
            ));
        };
        total += data.len();
        if total > MAX_TOTAL {
            return Err(format!(
                "attachments exceed {}MB (Gmail cap)",
                MAX_TOTAL / 1024 / 1024
            ));
        }
        let content_type = ct_opt.unwrap_or_else(|| guess_content_type(&filename).to_string());
        out.push(Attachment {
            filename,
            content_type,
            data,
        });
    }
    Ok(out)
}

/// What an approver sees of each held attachment: its name, type and size,
/// never its bytes or the path of a file on disk. Each one is read the way a
/// release reads it (`parse_attachments`), so `ok: false` means the send
/// would fail on it too: the file is gone, or the data is not valid.
pub(crate) fn attachment_summaries(payload: &Value) -> Vec<Value> {
    let Some(list) = payload.get("attachments").and_then(Value::as_array) else { return vec![] };
    list.iter().enumerate().map(|(i, a)| match parse_attachments(&json!({ "attachments": [a] })) {
        Ok(mut v) if v.len() == 1 => {
            let a = v.remove(0);
            json!({ "index": i, "filename": a.filename, "content_type": a.content_type, "size": a.data.len(), "ok": true })
        }
        _ => {
            let name = a.get("filename").and_then(Value::as_str).map(str::to_string)
                .or_else(|| a.get("path").and_then(Value::as_str)
                    .and_then(|p| std::path::Path::new(p).file_name()).map(|n| n.to_string_lossy().to_string()))
                .unwrap_or_else(|| "attachment".into());
            json!({ "index": i, "filename": name, "content_type": Value::Null, "size": Value::Null, "ok": false })
        }
    }).collect()
}

/// GET /api/email/approvals/{id}/attachments/{index}: the bytes of one held
/// attachment, inline, for the approval card's preview. Read through the
/// same parse as the send, so what previews is what would go out. Served
/// sandboxed and not sniffed: a held HTML file must not run as the dashboard.
pub async fn approval_attachment(
    Extension(ctx): Extension<Arc<EmailCtx>>,
    axum::extract::Path((id, index)): axum::extract::Path<(String, usize)>,
) -> Response {
    let Some(doc) = crate::api::email_approval::peek(ctx.client.home(), &id) else {
        return err(StatusCode::NOT_FOUND, json!({ "error": "no held draft with that id", "id": id }));
    };
    let Some(a) = doc["payload"]["attachments"].get(index).cloned() else {
        return err(StatusCode::NOT_FOUND, json!({ "error": "that draft has no attachment at that index", "id": id, "index": index }));
    };
    match parse_attachments(&json!({ "attachments": [a] })) {
        Ok(mut v) if v.len() == 1 => {
            let a = v.remove(0);
            tracing::info!(approval_id = %id, index, bytes = a.data.len(), measured = true, n_considered = 1,
                verdict = "email_approval_attachment_served", "[email] a held attachment was opened for review");
            let fname = a.filename.replace(['"', '\r', '\n'], "");
            (
                [
                    (axum::http::header::CONTENT_TYPE, a.content_type),
                    (axum::http::header::CONTENT_DISPOSITION, format!("inline; filename=\"{fname}\"")),
                    (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
                    (axum::http::header::CONTENT_SECURITY_POLICY, "sandbox".to_string()),
                    (axum::http::header::CACHE_CONTROL, "private, no-store".to_string()),
                ],
                a.data,
            ).into_response()
        }
        _ => {
            tracing::warn!(approval_id = %id, index, measured = true, n_considered = 1,
                verdict = "email_approval_attachment_unreadable",
                "[email] a held attachment cannot be read; its release would fail the same way");
            err(StatusCode::GONE, json!({ "error": "this attachment cannot be read (the file is gone or its data is not valid); the send would fail on it", "id": id, "index": index }))
        }
    }
}

/// The attachments as a held send keeps them: their bytes, read when the send
/// is held (owner, 2026-11-09: "make sure the attachment works"). A
/// `{"path": ...}` kept as a path was read again only at release: a temp file
/// gone by then failed the send, and a file changed since went out with bytes
/// the approver never saw. A bad path is refused now, while the worker can fix it.
fn frozen_attachments(body: &Value) -> Result<Value, String> {
    let atts = parse_attachments(body)?;
    if atts.is_empty() {
        return Ok(Value::Null);
    }
    Ok(Value::Array(
        atts.into_iter()
            .map(|a| {
                json!({
                    "filename": a.filename, "content_type": a.content_type,
                    "content_base64": base64::engine::general_purpose::STANDARD.encode(&a.data),
                })
            })
            .collect(),
    ))
}

/// Feed a real Gmail outcome into the registry (RR-0073). Auth-shaped
/// failures are `Unavailable` (re-auth needed / no token); transient ones
/// `Degraded`; success is the only path to `Available`.
fn report_outcome(reg: &IntegrationRegistry, result: &Result<(), String>) {
    match result {
        Ok(()) => reg.set("email", IntegrationState::Available),
        Err(e) if e.contains("invalid_grant") || e.contains("not_connected") => {
            reg.set("email", IntegrationState::Unavailable { reason: e.clone() })
        }
        Err(e) => reg.set("email", IntegrationState::Degraded { reason: e.clone() }),
    }
}

/// The Mail.app/AppleScript fallback is not ported (module docs): refuse
/// honestly with the way out, never pretend to send.
fn applescript_not_ported(account: &str) -> Response {
    err(
        StatusCode::NOT_IMPLEMENTED,
        json!({
            "error": format!(
                "'{account}' is not a connected Gmail account and the Mail.app/AppleScript \
                 fallback is not ported to this server — connect it \
                 (GET /api/gmail/auth?account={account}) or use a connected account"
            ),
            "connected_hint": "GET /api/gmail/accounts lists connected accounts",
        }),
    )
}

/// Refuse a SEND/REPLY whose from-address is not a connected Gmail account, AND
/// record the attempt where a human already looks (GE-621, prevention-a + its
/// observability half). Refusing was already correct — the Rust server never had
/// the silent Mail.app fallback that sent 3 replies from the owner's personal account
/// off-ledger. But the refusal wrote NOTHING to /api/email/log or the server log,
/// so an off-account attempt left no trace: the API did the right thing invisibly.
/// Now every refused send lands in the audited log (`via: "refused"`, `refused:
/// true`) and a WARN, so a sweep of /api/email/log catches "someone keeps trying
/// to send from a non-connected account" — the early-warning signal for the whole
/// class (two-fixes rule). Read endpoints (inbox/search) keep the quiet refusal:
/// a read from an unconnected account is benign and frequent, not an incident.
/// The account a send with no `from` goes out from: the only connected one, when
/// there is exactly one (a Cloud server has hello@amux.io and nothing else).
/// With several, an empty `from` stays empty and the send is refused by name.
fn default_from(connected: &[String], from: String) -> String {
    match connected {
        [only] if from.trim().is_empty() => only.clone(),
        _ => from,
    }
}

fn refuse_send(ctx: &EmailCtx, headers: &HeaderMap, endpoint: &str, account: &str) -> Response {
    tracing::warn!(
        endpoint, from = %account,
        "email {endpoint} REFUSED: from-address is not a connected Gmail account \
         (no silent Mail.app fallback) — recorded to /api/email/log (GE-621)"
    );
    email_log(
        ctx.client.home(),
        json!({
            "endpoint": endpoint,
            "via": "refused",
            "refused": true,
            "from": account,
            "reason": "from-address is not a connected Gmail account; \
                       Mail.app/AppleScript fallback is not ported",
            "session": hdr_worker(headers),
        }),
    );
    applescript_not_ported(account)
}

const ADDR_RE: &str = r"^[^@\s]+@[^@\s]+\.[^@\s]+$";

fn bad_addrs(list: &str) -> Vec<String> {
    let re = regex::Regex::new(ADDR_RE).expect("static regex");
    list.split(',')
        .map(str::trim)
        .filter(|a| !a.is_empty() && !re.is_match(a))
        .map(String::from)
        .collect()
}

// ---- POST /api/email/send -------------------------------------------------

pub async fn send(
    axum::extract::State(state): axum::extract::State<AppState>,
    Extension(ctx): Extension<Arc<EmailCtx>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let headers = held_unless_owner(&state, headers);
    // Reject threading headers — Python's exact refusal (threaded replies
    // belong on /reply, where In-Reply-To/References are derived correctly).
    for forbidden_key in ["in_reply_to", "references", "inReplyTo"] {
        if body
            .get(forbidden_key)
            .map(|v| !v.is_null() && v != &json!(""))
            .unwrap_or(false)
        {
            return err(
                StatusCode::BAD_REQUEST,
                json!({
                    "error": format!(
                        "'{forbidden_key}' is not supported on /api/email/send — \
                         Mail.app cannot set custom headers on outgoing messages. \
                         Use POST /api/email/reply to reply in-thread."
                    )
                }),
            );
        }
    }
    let to = body_str(&body, "to");
    let subject = body_str(&body, "subject");
    let message = body_str(&body, "body");
    let cc = body_str(&body, "cc");
    let mut from_acct = body_str(&body, "from");
    // CONNECTOR SCOPE (AMUX-3103): enforced before anything is sent, and keyed on
    // the SERVER-VERIFIED caller header rather than anything in the body — a lane
    // must not be able to widen its own scope by claiming a different worker
    // (AMUX-1768 is the same principle for message provenance).
    if let Some(lane) = hdr_lane(&headers) {
        match gmail_scope_check(&crate::api::session_verbs::home(), &lane, &from_acct) {
            Err(denial) => return err(StatusCode::FORBIDDEN, denial),
            Ok(Some(defaulted)) => from_acct = defaulted,
            Ok(None) => {}
        }
    }
    if to.is_empty() || subject.is_empty() || message.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "to, subject, and body are required" }),
        );
    }
    // A CRM touch this email carries out (crm_email.rs): checked before
    // anything is sent or held, marked done only once the email leaves.
    // No visible unsubscribe footer: these leave from the owner's own mailbox
    // (owner, 12-04 11:37: "these are emails from my personal email"). The
    // List-Unsubscribe header still rides along (crm_email::unsubscribe_headers).
    let crm_touch = crate::api::crm_email::touch_of(&body);
    if let Err(refusal) = crate::api::crm_email::check(ctx.crm_store.as_ref(), &crm_touch) {
        return err(StatusCode::BAD_REQUEST, refusal);
    }
    // to/cc may be comma-separated lists; validate each part (Python
    // parity, including the error strings).
    let bad_to = bad_addrs(&to);
    if !bad_to.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("invalid email address: {}", bad_to.join(", ")) }),
        );
    }
    let bad_cc = bad_addrs(&cc);
    if !bad_cc.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("invalid cc address: {}", bad_cc.join(", ")) }),
        );
    }

    let connected = ctx.client.connected_accounts();
    // A file mailbox (integrations/local_mailbox.rs) is DRAFT-ONLY: a worker's
    // send from it is held like any other, so its owner sees the draft, and it
    // can never be released (`approve` refuses it by name). With no Gmail
    // account connected, the only file mailbox is the default `from`.
    let drafts_only = crate::integrations::local_mailbox::accounts(ctx.client.home());
    from_acct = default_from(if connected.is_empty() { &drafts_only } else { &connected }, from_acct);
    let draft_only = drafts_only.contains(&from_acct) && !connected.contains(&from_acct);
    // A send no connected account can make is refused HERE, before the hold:
    // frozen with an empty `from`, the contoso worker's draft on sandbox failed
    // every release with "invalid connector account or family" (2026-11-12).
    if !connected.contains(&from_acct) && !(draft_only && hdr_lane(&headers).is_some()) {
        return refuse_send(&ctx, &headers, "send", &from_acct);
    }

    // The CRM's sending pool sends only through the CRM: the owner approves a
    // touch once and runtime_jobs/crm_sender.rs sends it, spaced and capped.
    // A worker sending from a pool inbox here would be a second, unspaced
    // send of the same email (owner, 2026-11-27, Instantly parity).
    if hdr_lane(&headers).is_some() {
        let store = state.store.clone();
        let acct = from_acct.to_lowercase();
        let pooled = tokio::task::spawn_blocking(move || {
            store.read().ok().map(|c| c.query_row("SELECT 1 FROM crm_mailboxes WHERE address=?1", [&acct], |_| Ok(true)).unwrap_or(false)).unwrap_or(false)
        }).await.unwrap_or(false);
        if pooled {
            tracing::info!(from = %from_acct, measured = true, n_considered = 1, verdict = "crm_pool_send_by_crm", "a worker send from a CRM pool inbox was refused: the CRM sends those");
            return err(StatusCode::CONFLICT, json!({
                "error": format!("{from_acct} is in the CRM's sending pool: the CRM sends its email itself once the owner approves the touch"),
                "code": "crm_pool_send_by_crm",
                "next": "draft the email touch (PATCH /api/crm/touches/<id> with a first line Subject: ...); the owner approves it and the CRM sends it from the pool",
            }));
        }
    }

    // Set when the signup-welcome rule let this send through (email_welcome.rs).
    let mut welcome_to: Option<String> = None;
    // EXTERNAL-SEND APPROVAL GATE (AMUX-3510) — before the etiquette guards:
    // a worker-originated send reaching any non-internal recipient is frozen
    // for a human, not sent. See email_approval.rs for the incident and the
    // full contract; the refusal is itself a ledger row so a gated send
    // nobody approves still left a trace.
    if let Some(lane) = hdr_lane(&headers) {
        let home = ctx.client.home().to_path_buf();
        let externals = crate::api::email_approval::external_recipients(
            &format!("{to},{cc}"),
            &crate::api::email_approval::internal_domains(&home),
            &connected,
        );
        // A standing rule that lets this send skip the hold is recorded
        // every time it is used (governance PR 6, A4: nothing silent).
        let mut bypass = if externals.is_empty() {
            None
        } else {
            crate::api::email_scope::bypass_rule(&home, &lane)
        };
        // A remembered "always" for exactly these recipients (governance PR 12).
        if bypass.is_none() && !externals.is_empty() {
            let key = crate::api::approval_cards::email_key(&externals);
            if let Some(sa) = crate::api::approval_cards::standing_use(
                "email", &lane, &key, None, &format!("email:standing:{key}"), &subject).await
            {
                bypass = Some(format!("standing approval SA-{sa}"));
            }
        }
        // A CRM touch the owner already approved, sent as approved (crm_email.rs).
        if bypass.is_none() && !externals.is_empty() {
            bypass = crate::api::crm_email::approved_touch_release(ctx.crm_store.as_ref(), &crm_touch, &externals, &message);
        }
        // The signup-welcome rule (email_welcome.rs): an owner-set, capped,
        // one-per-recipient exception, asked for by name in the body.
        if bypass.is_none() && !externals.is_empty() && body_str(&body, "rule") == crate::api::email_welcome::RULE {
            match crate::api::email_welcome::check(&home, &lane, &from_acct, &to, &externals, chrono::Utc::now().timestamp()) {
                Ok(recipient) => {
                    // Still checked like a held draft would be: dead links
                    // and an earlier send to the same person refuse it.
                    let links = crate::api::email_links::check(&message).await;
                    if let Some(refused) = dead_links_refusal(&ctx, &lane, "send", &to, &subject, &links) {
                        return refused;
                    }
                    let prior = crate::api::email_prior::check(&home, &lane, &externals, &subject);
                    if let Some(refused) = crate::api::email_prior::refusal(&prior, &lane, "send", &subject, &body_str(&body, "resend_reason")) {
                        email_log(ctx.client.home(), json!({"endpoint": "send", "blocked": "already_sent",
                            "from": from_acct, "to": to, "subject": subject, "session": lane, "rule": crate::api::email_welcome::RULE}));
                        return err(StatusCode::CONFLICT, refused);
                    }
                    tracing::info!(session = %lane, to = %recipient, measured = true, n_considered = 1,
                        verdict = "email_welcome_rule_applied", "[email] a signup welcome sends under the owner's rule");
                    bypass = Some(format!("rule {}", crate::api::email_welcome::RULE));
                    welcome_to = Some(recipient);
                }
                Err(why) => tracing::warn!(session = %lane, to = %to, why = %why, measured = true, n_considered = 1,
                    verdict = "email_welcome_rule_not_applied", "[email] a send asked for the signup-welcome rule and is held instead"),
            }
        }
        if let Some(rule) = &bypass {
            crate::api::email_scope::record_bypass(Some(&state), &home, &lane, rule, "send", &externals).await;
        }
        if !externals.is_empty() && bypass.is_none() {
            // The conversation it was written in (`amux email send --conv`),
            // so Chat shows a held draft in that conversation and no other
            // (a goal check's draft appeared in an unrelated one, walkthrough v3).
            let conv = body_str(&body, "conv");
            let links = crate::api::email_links::check(&message).await;
            if let Some(refused) = dead_links_refusal(&ctx, &lane, "send", &to, &subject, &links) {
                return refused;
            }
            let mut voice = crate::api::crm_voice::check_text(&state, "email/email", &message, body.get("slop").map(truthy).unwrap_or(false)).await;
            if let Some(refused) = voice_refusal(&ctx, &lane, "send", &to, &subject, &mut voice, &body_str(&body, "voice_override")) {
                return refused;
            }
            // What already went to these people (owner, 2026-11-30: "always
            // check sent emails when you draft"). See email_prior.rs.
            let resend_reason = body_str(&body, "resend_reason");
            let prior = crate::api::email_prior::check(&home, &lane, &externals, &subject);
            if let Some(refused) = crate::api::email_prior::refusal(&prior, &lane, "send", &subject, &resend_reason) {
                email_log(ctx.client.home(), json!({"endpoint": "send", "blocked": "already_sent",
                    "from": from_acct, "to": to, "subject": subject, "session": lane}));
                return err(StatusCode::CONFLICT, refused);
            }
            let to_all = if cc.is_empty() { to.clone() } else { format!("{to}, cc {cc}") };
            let preview = json!({
                "endpoint": "send", "from": from_acct, "to": to, "cc": cc,
                "subject": subject,
                "body": message.chars().take(2000).collect::<String>(),
                "external_recipients": externals,
                "conv": (conv.starts_with("o:") && conv.len() < 64).then_some(conv),
                "links": links,
                "voice": voice,
                "sent_before": prior.history,
                // AF-1812: every channel, not only email, and the repeats a resend_reason
                // parked; approve refuses those without the owner's override_duplicate.
                "sent_elsewhere": recipient_sends(&ctx, &home, &externals),
                "repeats": prior.repeats,
                "resend_reason": (!resend_reason.trim().is_empty()).then_some(resend_reason.clone()),
                "outbound": crate::api::outbound::context("email", "send", &from_acct, &to_all, "", &subject, &message, &lane,
                    &crate::api::outbound::caller_context(&body)),
            });
            let attachments = match frozen_attachments(&body) {
                Ok(a) => a,
                Err(e) => return err(StatusCode::BAD_REQUEST, json!({ "error": e })),
            };
            let payload = json!({
                "from": from_acct, "to": to, "cc": cc, "subject": subject,
                "body": message,
                "signature": body.get("signature").cloned().unwrap_or(Value::Null),
                "attachments": attachments,
                "crm_touch_id": (!crm_touch.is_empty()).then_some(crm_touch.clone()),
            });
            return match crate::api::email_approval::request_approval(
                &home,
                &lane,
                "send",
                payload,
                preview.clone(),
            ) {
                Ok(crate::api::email_approval::Hold::RecipientHasPending(busy)) => {
                    recipient_busy_response(ctx.client.home(), &busy, "send", &lane, &to, &subject)
                }
                Ok(crate::api::email_approval::Hold::Parked(req)) => {
                    let id = req.id.clone();
                    email_log(
                        ctx.client.home(),
                        json!({
                            "endpoint": "send", "blocked": "approval_required",
                            "approval_id": id, "from": from_acct, "to": to,
                            "subject": subject, "session": lane,
                            "reused": req.reused, "requests": req.requests,
                        }),
                    );
                    tracing::warn!(
                        session = %lane, approval = %id, reused = req.reused,
                        requests = req.requests, draft_changed = req.draft_changed,
                        verdict = if req.reused { "email_approval_reused" } else { "email_approval_parked" },
                        "[email] EXTERNAL send from a worker held for human approval (AMUX-3510)"
                    );
                    crate::api::approval_cards::file(with_links(crate::api::approval_cards::email_ask(
                        &id, &lane, "send", &to, &subject, &externals), &preview)).await;
                    approval_required_response(&req, preview, &lane)
                }
                Err(e) => err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": format!("could not record the approval request: {e} — NOT sent") }),
                ),
            };
        }
    }
    // Not held (an internal recipient, or a lane allowed to send outside): a
    // draft-only mailbox still sends nothing.
    if draft_only {
        return refuse_send(&ctx, &headers, "send", &from_acct);
    }

    // NEW-THREAD GUARD (AMUX-1739): a /send to an EXTERNAL recipient with an
    // active thread fragments a customer conversation. Block with the
    // candidate so replying stays the DEFAULT; a new thread requires an
    // explicit force_new_thread. Own-domain/connected recipients exempt;
    // fails open on Gmail API errors (latest_matching -> None).
    if !body.get("force_new_thread").map(truthy).unwrap_or(false) {
        let conn_lc: Vec<String> = connected.iter().map(|a| a.to_lowercase()).collect();
        let ext_rcpts: Vec<String> = to
            .split(',')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .filter(|a| {
                let al = a.to_lowercase();
                !conn_lc.contains(&al)
                    && !OUR_DOMAINS.iter().any(|d| al.ends_with(&format!("@{d}")))
            })
            .map(String::from)
            .collect();
        let win = body
            .get("thread_window_days")
            .and_then(Value::as_i64)
            .unwrap_or(14)
            .clamp(1, 90);
        for r in &ext_rcpts {
            let mut cand = None;
            for acct in &connected {
                cand = ctx.client.latest_matching(acct, "", r, "", win).await;
                if cand.is_some() {
                    break;
                }
            }
            if let Some(cand) = cand {
                tracing::info!(recipient = %r, "new-thread guard: blocked /send (active thread)");
                return err(
                    StatusCode::CONFLICT,
                    json!({
                        "error": format!(
                            "{r} has an active thread in the last {win} days — \
                             replying in-thread is the default; opening a new thread \
                             must be explicit"
                        ),
                        "blocked": true,
                        "recipient": r,
                        "candidate_thread": cand,
                        "reply_instead": {
                            "endpoint": "POST /api/email/reply",
                            "body": {
                                "message_id": cand.get("message_id").cloned().unwrap_or(json!("")),
                                "body": "...",
                                "from": if from_acct.is_empty() { "owner@mixpeek.com".to_string() } else { from_acct.clone() },
                            },
                        },
                        "or_force": {
                            "force_new_thread": true,
                            "note": "resend with this flag to deliberately start a new thread",
                        },
                    }),
                );
            }
        }
    }

    // Python: `body.get("signature", True) is not False` — only a literal
    // false disables the signature.
    let include_sig = body.get("signature") != Some(&Value::Bool(false));
    let attachments = match parse_attachments(&body) {
        Ok(a) => a,
        Err(e) => return err(StatusCode::BAD_REQUEST, json!({ "error": e })),
    };
    if !from_acct.is_empty() && connected.contains(&from_acct) {
        let res = ctx
            .client
            .compose_send_with_headers(
                &from_acct,
                &to,
                &subject,
                &message,
                &cc,
                "",
                "",
                "",
                include_sig,
                &attachments,
                &crate::api::crm_email::unsubscribe_headers(&crm_touch, &from_acct),
            )
            .await;
        report_outcome(
            &ctx.registry,
            &res.as_ref().map(|_| ()).map_err(Clone::clone),
        );
        return match res {
            Err(e) => email_err(&e),
            Ok(res) => {
                crate::api::crm_email::sent(ctx.crm_store.as_ref(), &crm_touch, "send", &res, None, &from_acct).await;
                if let Some(r) = welcome_to.as_deref() {
                    crate::api::email_welcome::record(ctx.client.home(), &hdr_worker(&headers).unwrap_or_default(), r, chrono::Utc::now().timestamp());
                }
                email_log(
                    ctx.client.home(),
                    json!({
                        "endpoint": "send", "via": "gmail", "from": from_acct,
                        // The touch this send carried out: the CRM's capture
                        // skips a row that names one (crm_email::sent already
                        // recorded it), so the person's activity shows it once.
                        "crm_touch": (!crm_touch.is_empty()).then_some(crm_touch.clone()),
                        "to": to, "cc": if cc.is_empty() { Value::Null } else { json!(cc) },
                        "subject": subject,
                        "body_chars": message.chars().count(),
                        "body_preview": message.chars().take(240).collect::<String>(),
                        "id": res.get("id").cloned().unwrap_or(Value::Null),
                        "thread_id": res.get("thread_id").cloned().unwrap_or(Value::Null),
                        "session": hdr_worker(&headers),
                        "rule": welcome_to.as_ref().map(|_| crate::api::email_welcome::RULE),
                    }),
                );
                Json(json!({
                    "ok": true, "delivered": true, "delivered_reason": "departed",
                    "to": to, "subject": subject, "from": from_acct,
                    "cc": if cc.is_empty() { Value::Null } else { json!(cc) },
                    "via": "gmail",
                    "id": res.get("id").cloned().unwrap_or(Value::Null),
                    "thread_id": res.get("thread_id").cloned().unwrap_or(Value::Null),
                    "message_id": res.get("message_id").or_else(|| res.get("id")).cloned().unwrap_or(Value::Null),
                    "rule": welcome_to.as_ref().map(|_| crate::api::email_welcome::RULE),
                    "signature_included": res.get("signature_included").cloned().unwrap_or(Value::Null),
                }))
                .into_response()
            }
        };
    }
    refuse_send(&ctx, &headers, "send", &from_acct)
}

use super::py_truthy as truthy;

// ---- POST /api/email/reply ------------------------------------------------

pub async fn reply(
    axum::extract::State(state): axum::extract::State<AppState>,
    Extension(ctx): Extension<Arc<EmailCtx>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let headers = held_unless_owner(&state, headers);
    reply_with(Some(&state), ctx, headers, body).await
}

/// `reply` for in-process callers that hold no `AppState` (the email bridge).
/// Without a store a hold bypass is still counted and logged, but its policy
/// receipt is skipped and says so (`email_bypass_receipt_unwritten`).
pub async fn reply_with(
    state: Option<&AppState>,
    ctx: Arc<EmailCtx>,
    headers: HeaderMap,
    body: Value,
) -> Response {
    let mut message_id = body_str(&body, "message_id");
    let crm_touch = crate::api::crm_email::touch_of(&body);
    let reply_body = body_str(&body, "body");
    if let Err(refusal) = crate::api::crm_email::check(ctx.crm_store.as_ref(), &crm_touch) {
        return err(StatusCode::BAD_REQUEST, refusal);
    }
    let reply_all = body.get("reply_all").map(truthy).unwrap_or(false);
    let from_acct = body_str(&body, "from");
    let dry_run = body.get("dry_run").map(truthy).unwrap_or(false);
    let connected = ctx.client.connected_accounts();

    // REPLY-BY-SELECTOR (AMUX-1739): resolve "the latest message from X"
    // server-side; dry_run returns the target WITHOUT sending.
    let mut resolved: Option<Value> = None;
    if message_id.is_empty() {
        let sel_from = body_str(&body, "reply_to_latest_from");
        if !sel_from.is_empty() {
            let subj_c = body_str(&body, "subject_contains");
            let pref = body_str(&body, "from");
            let mut accts: Vec<String> = Vec::new();
            if connected.contains(&pref) {
                accts.push(pref.clone());
            }
            accts.extend(connected.iter().filter(|a| **a != pref).cloned());
            for a in &accts {
                resolved = ctx
                    .client
                    .latest_matching(a, &sel_from, "", &subj_c, 0)
                    .await;
                if resolved.is_some() {
                    break;
                }
            }
            match &resolved {
                Some(r) => {
                    message_id = r
                        .get("message_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                }
                None => {
                    let mut msg = format!("no message from {sel_from}");
                    if !subj_c.is_empty() {
                        msg.push_str(&format!(" with subject containing {subj_c:?}"));
                    }
                    msg.push_str(" found in any connected account");
                    return err(StatusCode::NOT_FOUND, json!({ "error": msg }));
                }
            }
        }
    }
    if message_id.is_empty() || (reply_body.is_empty() && !dry_run) {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "message_id (or reply_to_latest_from) and body are required" }),
        );
    }
    if dry_run {
        return Json(json!({
            "ok": true, "delivered": false, "delivered_reason": "dry_run",
            "dry_run": true, "would_reply_to": message_id,
            "resolved": resolved,
            "note": "no email sent — repeat without dry_run to send",
        }))
        .into_response();
    }
    let gmail_from = if from_acct.is_empty() {
        body_str(&body, "account")
    } else {
        from_acct.clone()
    };
    let include_sig = body.get("signature") != Some(&Value::Bool(false));
    let attachments = match parse_attachments(&body) {
        Ok(a) => a,
        Err(e) => return err(StatusCode::BAD_REQUEST, json!({ "error": e })),
    };
    // The caller's own cc on a reply: merged into the thread's (it used to be
    // dropped), shown in the approval preview and carried through approval.
    let extra_cc = body_str(&body, "cc");
    if !gmail_from.is_empty() && connected.contains(&gmail_from) {
        let allow_self = body.get("allow_self").map(truthy).unwrap_or(false);
        // EXTERNAL-SEND APPROVAL GATE (AMUX-3510), the /reply half — STRICTER
        // by construction, because a reply's recipients are the THREAD's, not
        // the caller's: the incident's one call reached four people it never
        // named. Resolve the fan-out first (the same lookup + plan the send
        // runs), classify, and freeze for a human if anyone external is on it.
        if let Some(lane) = hdr_lane(&headers) {
            let home = ctx.client.home().to_path_buf();
            let bypass = crate::api::email_scope::bypass_rule(&home, &lane);
            if let Some(rule) = &bypass {
                // The rule skips the external check before the thread's
                // recipients are looked up, so the receipt names the thread,
                // not resolved addresses: an extra provider lookup per exempt
                // reply would cost quota to annotate a receipt.
                let thread = vec![format!("thread of {message_id} (recipients not resolved)")];
                crate::api::email_scope::record_bypass(state, &home, &lane, rule, "reply", &thread).await;
            }
            if bypass.is_none() {
                let (r_to, r_cc, r_subject) = match ctx
                    .client
                    .resolve_reply_recipients_cc(&gmail_from, &message_id, reply_all, allow_self, &extra_cc)
                    .await
                {
                    Ok(v) => v,
                    Err(e) => return email_err(&e),
                };
                let externals = crate::api::email_approval::external_recipients(
                    &format!("{r_to},{r_cc}"),
                    &crate::api::email_approval::internal_domains(&home),
                    &connected,
                );
                let mut remembered = None;
                if !externals.is_empty() {
                    let key = crate::api::approval_cards::email_key(&externals);
                    remembered = crate::api::approval_cards::standing_use(
                        "email", &lane, &key, None, &format!("email:standing:{key}"), &r_subject).await;
                    if let Some(sa) = remembered {
                        crate::api::email_scope::record_bypass(state, &home, &lane,
                            &format!("standing approval SA-{sa}"), "reply", &externals).await;
                    }
                }
                if !externals.is_empty() && remembered.is_none() {
                    let links = crate::api::email_links::check(&reply_body).await;
                    if let Some(refused) = dead_links_refusal(&ctx, &lane, "reply", &r_to, &r_subject, &links) {
                        return refused;
                    }
                    let slop = body.get("slop").map(truthy).unwrap_or(false);
                    let mut voice = match state {
                        Some(st) => crate::api::crm_voice::check_text(st, "email/reply", &reply_body, slop).await,
                        None => json!({"measured": false, "why_unmeasured": "the email bridge holds no store", "slop": slop}),
                    };
                    if let Some(refused) = voice_refusal(&ctx, &lane, "reply", &r_to, &r_subject, &mut voice, &body_str(&body, "voice_override")) {
                        return refused;
                    }
                    let resend_reason = body_str(&body, "resend_reason");
                    let mut prior = crate::api::email_prior::check(&home, &lane, &externals, &r_subject);
                    // Only when it would refuse: a reply to a message the
                    // counterparty sent after our last send is not a repeat.
                    if !prior.repeats.is_empty() && resend_reason.trim().is_empty() {
                        if let Some(t) = ctx.client.answered_inbound_epoch(&gmail_from, &message_id).await {
                            crate::api::email_prior::answered_since(&mut prior, t, &lane);
                        }
                    }
                    if let Some(refused) = crate::api::email_prior::refusal(&prior, &lane, "reply", &r_subject, &resend_reason) {
                        email_log(ctx.client.home(), json!({"endpoint": "reply", "blocked": "already_sent",
                            "from": gmail_from, "to": r_to, "cc": r_cc, "in_reply_to": message_id,
                            "subject": r_subject, "session": lane}));
                        return err(StatusCode::CONFLICT, refused);
                    }
                    let mut extra = crate::api::outbound::caller_context(&body);
                    if extra.get("parent").is_none() {
                        extra["parent"] = reply_parent(&ctx, &gmail_from, &message_id).await;
                    }
                    let to_all = if r_cc.is_empty() { r_to.clone() } else { format!("{r_to}, cc {r_cc}") };
                    let preview = json!({
                        "endpoint": "reply", "from": gmail_from,
                        "in_reply_to": message_id, "reply_all": reply_all,
                        "to": r_to, "cc": r_cc, "subject": r_subject,
                        "body": reply_body.chars().take(2000).collect::<String>(),
                        "external_recipients": externals,
                        "links": links,
                        "voice": voice,
                        "sent_before": prior.history,
                        // AF-1812: every channel, not only email, and the repeats a resend_reason
                        // parked; approve refuses those without the owner's override_duplicate.
                        "sent_elsewhere": recipient_sends(&ctx, &home, &externals),
                        "repeats": prior.repeats,
                        "resend_reason": (!resend_reason.trim().is_empty()).then_some(resend_reason.clone()),
                        "outbound": crate::api::outbound::context("email", if reply_all { "reply all" } else { "reply" },
                            &gmail_from, &to_all, "", &r_subject, &reply_body, &lane, &extra),
                    });
                    let frozen = match frozen_attachments(&body) {
                        Ok(a) => a,
                        Err(e) => return err(StatusCode::BAD_REQUEST, json!({ "error": e })),
                    };
                    let payload = json!({
                        "from": gmail_from, "message_id": message_id,
                        "body": reply_body, "reply_all": reply_all,
                        "allow_self": allow_self, "cc": extra_cc,
                        "signature": body.get("signature").cloned().unwrap_or(Value::Null),
                        "attachments": frozen,
                        "crm_touch_id": (!crm_touch.is_empty()).then_some(crm_touch.clone()),
                    });
                    return match crate::api::email_approval::request_approval(
                        &home,
                        &lane,
                        "reply",
                        payload,
                        preview.clone(),
                    ) {
                        Ok(crate::api::email_approval::Hold::RecipientHasPending(busy)) => {
                            recipient_busy_response(ctx.client.home(), &busy, "reply", &lane, &r_to, &r_subject)
                        }
                        Ok(crate::api::email_approval::Hold::Parked(req)) => {
                            let id = req.id.clone();
                            email_log(
                                ctx.client.home(),
                                json!({
                                    "endpoint": "reply", "blocked": "approval_required",
                                    "approval_id": id, "from": gmail_from,
                                    "to": r_to, "cc": r_cc, "in_reply_to": message_id,
                                    "subject": r_subject, "session": lane,
                                    "reused": req.reused, "requests": req.requests,
                                }),
                            );
                            tracing::warn!(
                                session = %lane, approval = %id, reused = req.reused,
                                requests = req.requests, draft_changed = req.draft_changed,
                                verdict = if req.reused { "email_approval_reused" } else { "email_approval_parked" },
                                "[email] EXTERNAL reply from a worker held for human approval (AMUX-3510)"
                            );
                            crate::api::approval_cards::file(with_links(crate::api::approval_cards::email_ask(
                                &id, &lane, "reply", &r_to, &r_subject, &externals), &preview)).await;
                            approval_required_response(&req, preview, &lane)
                        }
                        Err(e) => err(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({ "error": format!("could not record the approval request: {e} — NOT sent") }),
                        ),
                    };
                }
            }
        }
        let res = ctx
            .client
            .reply_send_cc(
                &gmail_from,
                &message_id,
                &reply_body,
                include_sig,
                reply_all,
                allow_self,
                &attachments,
                &extra_cc,
            )
            .await;
        report_outcome(
            &ctx.registry,
            &res.as_ref().map(|_| ()).map_err(Clone::clone),
        );
        return match res {
            Err(e) => email_err(&e),
            Ok(res) => {
                crate::api::crm_email::sent(ctx.crm_store.as_ref(), &crm_touch, "reply", &res, None, &gmail_from).await;
                email_log(
                    ctx.client.home(),
                    json!({
                        "endpoint": "reply", "via": "gmail", "from": gmail_from,
                        "crm_touch": (!crm_touch.is_empty()).then_some(crm_touch.clone()),
                        // Resolved by reply_send from the anchor message (GT-58):
                        // without these, no ledger consumer could attribute a
                        // reply to a recipient (AMUX-1897), and gtm's corrective
                        // sender had to confirm sends via Sent-mailbox search.
                        "to": res.get("to").cloned().unwrap_or(Value::Null),
                        "cc": res.get("cc").cloned().unwrap_or(Value::Null),
                        "subject": res.get("subject").cloned().unwrap_or(Value::Null),
                        "in_reply_to": message_id, "reply_all": reply_all,
                        "body_chars": reply_body.chars().count(),
                        "body_preview": reply_body.chars().take(240).collect::<String>(),
                        "id": res.get("id").cloned().unwrap_or(Value::Null),
                        "thread_id": res.get("thread_id").cloned().unwrap_or(Value::Null),
                        "session": hdr_worker(&headers),
                    }),
                );
                Json(json!({
                    "ok": true, "delivered": true, "delivered_reason": "departed",
                    "message_id": message_id, "reply_all": reply_all,
                    "to": res.get("to").cloned().unwrap_or(Value::Null),
                    "subject": res.get("subject").cloned().unwrap_or(Value::Null),
                    "from": gmail_from, "via": "gmail",
                    "id": res.get("id").cloned().unwrap_or(Value::Null),
                    "thread_id": res.get("thread_id").cloned().unwrap_or(Value::Null),
                    "orig_thread_id": res.get("orig_thread_id").cloned().unwrap_or(Value::Null),
                    "threaded": res.get("threaded").cloned().unwrap_or(Value::Null),
                    "signature_included": res.get("signature_included").cloned().unwrap_or(Value::Null),
                }))
                .into_response()
            }
        };
    }
    refuse_send(&ctx, &headers, "reply", &gmail_from)
}

/// The refusal every gated send/reply returns (AMUX-3510): the draft comes
/// BACK with an approval id instead of going out. The worker's next honest
/// move is spelled out in the body, because the AMUX-2325 lesson is that a
/// refusal whose escape is unstated gets walked around off-trail.
/// A held send whose body links to a page that does not load is refused
/// before it is parked (email_links.rs), logged to the send ledger and as
/// `verdict=email_dead_links`.
fn dead_links_refusal(ctx: &EmailCtx, lane: &str, endpoint: &str, to: &str, subject: &str, links: &Value) -> Option<Response> {
    let refused = crate::api::email_links::refusal(links)?;
    email_log(
        ctx.client.home(),
        json!({"endpoint": endpoint, "blocked": "email_dead_links", "to": to, "subject": subject,
               "session": lane, "dead": refused["dead"]}),
    );
    tracing::warn!(session = %lane, endpoint, dead = %refused["dead"], verdict = "email_dead_links",
        "[email] held send refused: a link in the body does not load");
    Some(err(StatusCode::UNPROCESSABLE_ENTITY, refused))
}

/// A worker's held send in the owner's voice (crm_voice.rs, VOX with sender
/// owner; owner 2026-11-24: "everything should use my founder voice"): a body
/// that breaks a rule is refused with the problems unless the worker sends
/// `voice_override` with its reason, which rides the card. Logged as
/// `verdict=email_voice_refused` or `email_voice_flagged`.
fn voice_refusal(ctx: &EmailCtx, lane: &str, endpoint: &str, to: &str, subject: &str, voice: &mut Value, why: &str) -> Option<Response> {
    if voice["ok"] != json!(false) {
        return None;
    }
    let problems = voice["problems"].clone();
    if why.trim().is_empty() {
        email_log(
            ctx.client.home(),
            json!({"endpoint": endpoint, "blocked": "email_voice", "to": to, "subject": subject, "session": lane, "problems": problems}),
        );
        tracing::warn!(session = %lane, endpoint, problems = %problems, verdict = "email_voice_refused",
            "[email] held send refused: the body breaks the owner's voice");
        let list = problems.as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; ")).unwrap_or_default();
        return Some(err(StatusCode::UNPROCESSABLE_ENTITY, json!({
            "error": format!("not held: the email breaks the owner's voice ({}): {list}. Rewrite it, or send voice_override with the reason it should go as written; nothing was parked.",
                voice["voice"].as_str().unwrap_or("")),
            "code": "email_voice", "voice": voice.clone(),
        })));
    }
    voice["override"] = json!(why.trim());
    voice["flagged"] = json!(true);
    tracing::info!(session = %lane, endpoint, problems = %problems, verdict = "email_voice_flagged",
        "[email] held send breaks the owner's voice; parked flagged with the worker's reason");
    None
}

/// The link check's and the voice's lines on the approval card, so the owner
/// reads them before Approve.
/// The message a held reply answers, for its approval: who wrote it, when,
/// and its text. Best effort and bounded; a miss says why, so the card shows
/// "not shown: ..." rather than nothing.
async fn reply_parent(ctx: &EmailCtx, account: &str, message_id: &str) -> Value {
    let fetch = async {
        let meta = ctx.client.find_message_by_rfc822(account, message_id).await.ok_or("the message was not found in that mailbox")?;
        let gid = meta.get("id").and_then(Value::as_str).ok_or("the mailbox returned no message id")?.to_string();
        ctx.client.get_message_full(account, &gid).await.map_err(|_| "the message could not be read")
    };
    match tokio::time::timeout(std::time::Duration::from_secs(8), fetch).await {
        Ok(Ok(m)) => {
            let s = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let text = if s("body").trim().is_empty() { s("snippet") } else { s("body") };
            json!({"author": s("from"), "ts": s("date"), "subject": s("subject"), "text": text.chars().take(8000).collect::<String>()})
        }
        Ok(Err(why)) => json!({"why_unmeasured": why}),
        Err(_) => json!({"why_unmeasured": "reading the message took over 8 s"}),
    }
}

fn with_links(mut ask: crate::api::approval_cards::Ask, preview: &Value) -> crate::api::approval_cards::Ask {
    let links = &preview["links"];
    let line = if links["measured"] == json!(true) {
        links["summary"].as_str().unwrap_or("").to_string()
    } else {
        format!("not checked ({})", links["why_unmeasured"].as_str().unwrap_or("?"))
    };
    // The first lines of what would go out, so the owner can judge the send
    // from the card (needs-you clarity, 2026-12-20).
    if let Some(body) = preview["body"].as_str() {
        let first: Vec<String> = body.lines().map(str::trim).filter(|l| !l.is_empty()).take(4)
            .map(|l| format!("> {}", l.chars().take(200).collect::<String>())).collect();
        if !first.is_empty() {
            ask.desc.push_str(&format!("\n\nFirst lines of the email:\n{}\n", first.join("\n")));
        }
    }
    ask.desc.push_str(&format!("\nLinks: {line}\n{}", crate::api::crm_voice::card_line(&preview["voice"])));
    if let Some(sent) = preview["sent_before"].as_array() {
        if sent.is_empty() {
            ask.desc.push_str("\nSent before: nothing to these recipients in 30 days");
        } else {
            ask.desc.push_str(&format!("\nSent before to these recipients ({}):", sent.len()));
            for r in sent {
                ask.desc.push_str(&format!("\n- {} {} ({})", r["ts"].as_str().unwrap_or("").get(..16).unwrap_or(""),
                    r["subject"].as_str().unwrap_or("(no subject)"), r["session"].as_str().unwrap_or("?")));
            }
        }
        if let Some(why) = preview["resend_reason"].as_str() {
            ask.desc.push_str(&format!("\nSending again because: {why}"));
        }
    }
    if preview["outbound"].is_object() {
        ask.desc.push_str(&format!("\n\n{}", crate::api::outbound::context_desc(&preview["outbound"])));
        ask.meta["outbound"] = preview["outbound"].clone();
    }
    ask
}

/// What a draft held as lane `unattributed` tells its caller. An isolated
/// worker's shell has no AMUX_SESSION (its launch unsets it), so the
/// `X-Amux-Session: $AMUX_SESSION` every recipe shows goes out empty and the
/// owner's Outbound reads "unattributed" (mxp-presales, 2026-12-01). The CLI
/// names the worker from its pane or AMUX_ISOLATED_WORKER, so the fix is at
/// the call, in the answer the caller already reads.
const UNATTRIBUTED_HINT: &str = "this draft names no worker: your X-Amux-Session header was \
    empty (an isolated worker's shell has no AMUX_SESSION). It is held as `unattributed`. \
    Send with `amux email send` or `amux email reply`, which name your worker, or pass your \
    worker name in X-Amux-Session.";

/// 409 for a held email to someone who already has one waiting (owner rule,
/// 2026-12-09: "one person should never have more than one outbound message
/// waiting"). Nothing was parked; the caller changes the waiting draft or
/// withdraws it.
fn recipient_busy_response(
    home: &std::path::Path,
    busy: &crate::api::email_approval::Busy,
    endpoint: &str,
    lane: &str,
    to: &str,
    subject: &str,
) -> Response {
    email_log(home, json!({
        "endpoint": endpoint, "blocked": "email_recipient_has_pending", "session": lane,
        "to": to, "subject": subject, "existing_approval_id": busy.id,
        "existing_session": busy.session, "overlap": busy.overlap,
    }));
    let id = &busy.id;
    let mine = busy.session.eq_ignore_ascii_case(lane);
    err(
        StatusCode::CONFLICT,
        json!({
            "ok": false,
            "delivered": false,
            "delivered_reason": "refused",
            "code": "email_recipient_has_pending",
            "error": format!(
                "{} already has a held email waiting: {id} from '{}', subject {:?}{}. Nothing new was parked: \
                 one person never has more than one outbound message waiting.",
                busy.overlap.join(", "), busy.session, busy.subject,
                if busy.scheduled { " (approved for a scheduled send)" } else { "" }
            ),
            "existing": {
                "approval_id": id, "session": busy.session, "subject": busy.subject,
                "recipients": busy.overlap, "scheduled": busy.scheduled,
            },
            "what_to_do": if mine {
                json!({
                    "edit": format!("POST /api/email/approvals/{id}/edit {{\"body\": ..., \"subject\": ..., \"as_new\": true}} with your X-Amux-Session (any of the three; as_new turns a held reply into a new email and needs a subject)"),
                    "withdraw": format!("POST /api/email/approvals/{id}/withdraw with your X-Amux-Session, then send again"),
                })
            } else {
                json!({
                    "ask": format!("the waiting email belongs to '{}'. Ask that lane to edit or withdraw {id}, or wait for the owner's decision", busy.session),
                })
            },
        }),
    )
}

fn approval_required_response(
    req: &crate::api::email_approval::Requested,
    preview: Value,
    lane: &str,
) -> Response {
    let id = req.id.as_str();
    let unattributed = lane == UNATTRIBUTED_LANE;
    if unattributed {
        tracing::warn!(measured = true, n_considered = 1, approval = %id,
            verdict = "email_unattributed_caller_told",
            "[email] a draft with no worker header was held as `unattributed`; the caller was told how to name itself");
    }
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "unattributed": unattributed,
            "attribution_hint": if unattributed { json!(UNATTRIBUTED_HINT) } else { Value::Null },
            "ok": false,
            // AF-538. This shape carried `blocked`/`code` and NO `error`, so
            // `if d.get("error")` waved a PARKED send through as a send —
            // that is exactly how a parked founder email was appended to a
            // SENT ledger. `delivered` is present on BOTH shapes so the naive
            // read is right by default rather than reading an absent key.
            "delivered": false,
            "delivered_reason": "parked",
            "code": "approval_required",
            "approval_id": id,
            "preview": preview,
            "why": "external recipients + worker origin: the owner's rule (2026-08-22) — no email \
                    to anyone outside the internal domains without explicit per-message human \
                    approval",
            "what_to_do": "surface the preview to the owner (board card or your turn output) and \
                           STOP — do not send it again and do not approve it yourself. To change \
                           the words, edit this draft in place (below); a second send parks nothing new. \
                           A human approves from the dashboard origin: \
                           POST /api/email/approve/<approval_id> (no X-Amux-Session header). \
                           The approval stays pending until a human approves or discards it, \
                           and releases exactly the frozen draft. Asking again for the same \
                           recipient and subject returns this same id (AMUX-5240), and any \
                           other email to a person who already has one waiting is refused \
                           (email_recipient_has_pending). To fix it before it is approved: POST \
                           /api/email/approvals/<approval_id>/edit {\"body\": ..., \"subject\": ...} \
                           (add \"as_new\": true to turn a held reply into a new email). To take it \
                           back: POST /api/email/approvals/<approval_id>/withdraw.",
            // AMUX-5240: email approvals no longer expire. null rather than a
            // number, so no caller schedules a re-request against a deadline
            // that does not exist.
            "expires_in_s": Value::Null,
            "reused": req.reused,
            "requests": req.requests,
            "draft_changed": req.draft_changed,
            "draft_changed_note": if req.draft_changed {
                json!("your new body differs from the draft already waiting; the WAITING draft \
                       is what a human will approve. To put your new body on it, POST \
                       /api/email/approvals/<approval_id>/edit with {\"body\": ...}.")
            } else {
                Value::Null
            },
        })),
    )
        .into_response()
}

/// POST /api/email/reject/{id} — the human DISCARD (AMUX-3698).
///
/// Reported by proseware, and the owner hit the consequence directly: his approvals
/// banner showed two of proseware's `example.invalid` gate probes, and the only
/// button on it was "Approve & send". A human looking at a draft they do not
/// want has had exactly one move — wait an hour for the TTL — while the copy
/// underneath told them so.
///
/// That is ethos rule 3 on a HUMAN-facing surface: a constraint whose only exit
/// is the passage of time. It also means the queue cannot distinguish "pending a
/// decision" from "decided against, waiting to rot", so a glance at the banner
/// overstates what is actually awaiting judgment.
///
/// Attributed like approve, and for the same reason: a discard is a decision
/// about someone else's queued work, and "why was this not sent" is a question
/// the ledger could not answer for ANY unsent draft. It can now.
/// Hand a held email's text to the decision record: a held email lives in a
/// file, which the record's own reader cannot see.
fn stage_decision(id: &str, doc: &Value, edited: Option<String>) {
    let p = |k: &str| doc.get("payload").and_then(|p| p.get(k)).and_then(Value::as_str).unwrap_or("").to_string();
    let preview = doc.get("preview").cloned().unwrap_or(Value::Null);
    crate::api::decision_record::stage("email", id, crate::api::decision_record::Content {
        worker: doc.get("session").and_then(Value::as_str).unwrap_or("").to_string(),
        does: doc.get("endpoint").and_then(Value::as_str).unwrap_or("send").to_string(),
        proposal: p("body"),
        final_text: edited,
        context: json!({"to": resolved_envelope(&preview, "to", &p("to")), "cc": resolved_envelope(&preview, "cc", &p("cc")),
            "subject": resolved_envelope(&preview, "subject", &p("subject"))}),
        proposed_at: doc.get("created").and_then(Value::as_f64),
    });
}

pub async fn reject(
    Extension(ctx): Extension<Arc<EmailCtx>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    // WHO DISCARDS, FROM WHAT THE SERVER PROVED (governance PR 6). A proven
    // human is recorded as itself and verified, whatever X-Amux-Approver says;
    // a worker may withdraw only its own draft; an app none.
    let caller = crate::api::email_scope::resolve(&headers);
    let home = ctx.client.home().to_path_buf();
    let creator = crate::api::email_approval::peek(&home, &id)
        .and_then(|d| d.get("session").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    if matches!(caller, crate::api::email_scope::Caller::Unproven) {
        if let crate::api::human_proof::Verdict::Refused = crate::api::human_proof::check(&headers, "email_reject") {
            return crate::api::human_proof::refusal("email_reject");
        }
    }
    if let crate::api::email_scope::Gate::Refuse(why) = crate::api::email_scope::gate(&caller, "reject", &creator) {
        email_log(
            ctx.client.home(),
            json!({ "endpoint": "reject", "blocked": why, "approval_id": id, "session": creator,
                    "caller": caller.actor() }),
        );
        return crate::api::email_scope::refusal("reject", why);
    }
    // A worker withdrawing its OWN draft is not a decision on someone else's
    // request; every other caller is held to separation of duties.
    if !matches!(caller, crate::api::email_scope::Caller::Worker(_)) {
        if let Some(r) = crate::api::approval_cards::duties("email", &id, &headers) {
            return r;
        }
    }
    let (by, by_verified) = match &caller {
        crate::api::email_scope::Caller::Human { proven, .. } => (proven.actor(), true),
        crate::api::email_scope::Caller::Worker(lane) => (lane.clone(), false),
        crate::api::email_scope::Caller::App(app) => (app.clone(), false),
        crate::api::email_scope::Caller::Unproven => (
            headers
                .get("x-amux-approver")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| "unidentified".to_string()),
            false,
        ),
    };
    let reason = body
        .as_ref()
        .and_then(|b| b.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    // The creating lane may discard its OWN draft — unlike approve, where
    // self-release is the whole loop the gate exists to break. Withdrawing a
    // send you queued is not a bypass; refusing it would leave a worker that
    // notices its own mistake with no way to clean up after itself, which is
    // what left two probe drafts in the owner's banner.
    match crate::api::email_approval::discard(&home, &id, &by) {
        Some(doc) => {
            let session = doc
                .get("session")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            tracing::info!(
                approval = %id, session = %session, by = %by, reason = %reason,
                "[email] approval DISCARDED — the draft was never sent (AMUX-3698)"
            );
            stage_decision(&id, &doc, None);
            crate::api::approval_cards::resolved("email", &id, "rejected", &by,
                (!reason.is_empty()).then(|| reason.clone())).await;
            // AMUX-4974, second half. This row recorded WHO rejected and WHY
            // and never WHAT, so all 35 reject rows in the live ledger carried
            // an empty recipient and subject. The card asked whether that was
            // legitimate; it is not. The stored approval doc keeps both the
            // `preview` (which carries to/cc/subject for send AND reply, since
            // the reply preview resolves them when the draft is built) and the
            // frozen `payload`, so the envelope was available the whole time.
            //
            // `rejected_endpoint` is here because "endpoint": "reject" is the
            // ACTION, not the thing acted on, and without it a reader cannot
            // tell a refused reply from a refused send.
            let d_preview = doc.get("preview").cloned().unwrap_or(Value::Null);
            let d_payload = doc.get("payload").cloned().unwrap_or(Value::Null);
            let dp = |k: &str| {
                d_payload
                    .get(k)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            };
            email_log(
                ctx.client.home(),
                json!({
                    "endpoint": "reject", "approval_id": id, "session": session,
                    "rejected": true, "rejected_by": by, "reason": reason,
                    "approver_verified": by_verified,
                    "rejected_endpoint": doc.get("endpoint").cloned().unwrap_or(Value::Null),
                    "to": resolved_envelope(&d_preview, "to", &dp("to")),
                    "cc": resolved_envelope(&d_preview, "cc", &dp("cc")),
                    "subject": resolved_envelope(&d_preview, "subject", &dp("subject")),
                }),
            );
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "delivered": false,
                    "delivered_reason": "rejected", "rejected": true, "approval_id": id,
                             "was_for_session": session })),
            )
                .into_response()
        }
        None => err(
            StatusCode::NOT_FOUND,
            json!({ "error": crate::api::email_approval::fate(&home, &id) }),
        ),
    }
}

/// POST /api/email/approve/{id} — the human release (AMUX-3510). Refuses any
/// request carrying a worker origin: a worker approving its own held send is
/// the exact loop the gate exists to break.
/// The approve route: [`approve`], then the owner's edit (if any) told to the
/// worker that drafted the email (edit_feedback.rs). In-process callers that
/// release without a new edit call [`approve`] directly.
async fn approve_route(
    State(state): State<AppState>,
    ext: Extension<Arc<EmailCtx>>,
    headers: HeaderMap,
    path: Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let r = approve(ext, headers, path, body).await;
    crate::api::edit_feedback::deliver(&state).await;
    r
}

pub async fn approve(
    Extension(ctx): Extension<Arc<EmailCtx>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    // OPTIONAL edited body (AMUX-5021). The owner asked the approval banner for an
    // Edit mode: "make edit enter edit mode where i can edit it manually".
    //
    // The frozen payload is a safety property — what the worker drafted is what
    // sends — and a HUMAN rewriting it before release does not violate that,
    // because the human is the authority the gate defers to. What would violate
    // it is an edit nobody can see afterwards, so an edited approval is logged
    // as edited, with both byte counts.
    //
    // Last extractor, and Optional: a plain POST with no body still approves
    // the frozen draft exactly as before.
    body: Option<Json<Value>>,
) -> Response {
    // The owner's kill switch (governance PR 19) stops in-process releases too:
    // a scheduled send or an auto-approver calls this handler directly.
    if let Some(r) = crate::api::governance::kill_refusal("email_send", &headers) {
        return r;
    }
    // A signed-in member's requests carry `x-amux-session: member:<email>`,
    // which this check used to read as a worker origin, so no member could
    // approve (governance PR 6). Resolve from what the server proved first.
    let caller = crate::api::email_scope::resolve(&headers);
    if let crate::api::email_scope::Caller::Worker(lane) = &caller {
        tracing::warn!(
            session = %lane, approval = %id,
            "[email] a WORKER tried to approve a held external send — refused (AMUX-3510)"
        );
        return err(
            StatusCode::FORBIDDEN,
            json!({
                "error": "approval must come from a human context — this request carries a \
                          worker origin. Surface the preview to the owner instead.",
                "code": "worker_cannot_approve",
            }),
        );
    }
    // AUTHORIZE ON A POSITIVE, NEVER ON AN ABSENCE (proseware, AUTOD-48).
    //
    // THE BYPASS, measured against the live server, two calls and 743ms:
    //
    //   12:51:06  POST /api/email/send      X-Amux-Session: proseware  -> 403, apr_5da6...
    //   12:51:07  POST /api/email/approve/apr_5da6...   no headers    -> 200 approved:true
    //
    // Same shell, same lane, no human. The check above only ever stopped a lane
    // that VOLUNTEERED its identity while trying to bypass a control, which is
    // not a behaviour worth designing against. Absence of `X-Amux-Session` is
    // the one condition a worker can produce at will.
    //
    // AND THE LEDGER LIED ABOUT IT, which is worse than the bypass. The release
    // row read `approved_by: "dashboard (no worker origin)"` — an affirmative
    // false exculpation, inferred from an absence. Anyone auditing the 22 Aug
    // incident class would read that row and clear the lane. The send-path hole
    // proseware probed earlier degrades to `session='unattributed'`, a flag a
    // reader can act on; this one handed out a clean bill of health.
    //
    // WHAT THIS IS AND IS NOT. On a localhost box a worker can send any header,
    // so `X-Amux-Approver` is NOT a cryptographic boundary and nothing here
    // pretends otherwise. What it changes is the shape of the act: a bypass now
    // requires the lane to ASSERT a human identity under a name, instead of
    // obtaining one by omitting a field. The ledger then records the claim as a
    // claim (`approver_verified: false`) rather than manufacturing a fact.
    //
    // A real boundary needs an auth distinction the localhost bypass currently
    // erases — see AMUX-3699. Fixing that is not a reason to leave this.
    // A signed-in member is the one approver the server can PROVE: the marker is
    // set by the member middleware and stripped from inbound requests. Anyone
    // else is a named claim, recorded as such.
    let member = super::org::local_member_actor(&headers).map(str::to_string);
    // WHO MAY RELEASE MAIL: the existing member roles (owner, 2026-11-12: "We
    // should have existing rbac levels for users in amux"). Any member can see a
    // held draft; releasing one takes an admin, like the vault does.
    if let Some(actor) = member.as_deref() {
        if !super::org::local_member_is_admin(&headers) {
            let email = actor.strip_prefix("member:").unwrap_or(actor);
            tracing::warn!(
                member = %actor, approval = %id,
                "[email] approve refused: member is not an admin"
            );
            return err(
                StatusCode::FORBIDDEN,
                json!({
                    "error": format!(
                        "{email} can see this draft, but releasing email takes an admin. The \
                         server owner can make them one under Members. The draft is still pending."
                    ),
                    "code": "member_not_admin",
                }),
            );
        }
    }
    // WHO DECIDED, PROVEN WHERE IT CAN BE (governance PR 2, human_proof.rs).
    // The owner bearer, a verified member or an in-process owner policy is a
    // FINDING: `approved_by` is that identity and `approver_verified: true`.
    // Without one, the old rule stands: the request must NAME its approver,
    // and the ledger records the name as a claim (`approver_verified: false`).
    // That is only with AMUX_ANONYMOUS_IS_OWNER=off; otherwise it is refused.
    let claimed = headers
        .get("x-amux-approver")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let (approver, approver_verified) = match crate::api::human_proof::check(&headers, "email_approve") {
        crate::api::human_proof::Verdict::Refused => {
            email_log(
                ctx.client.home(),
                json!({
                    "endpoint": "approve", "blocked": "anonymous_refused", "approval_id": id,
                    "approver_claimed": claimed, "approver_verified": false,
                }),
            );
            return crate::api::human_proof::refusal("email_approve");
        }
        // An owner policy releasing in-process (the scheduled send, the
        // needs-input auto-approver) carries the name it acts under.
        crate::api::human_proof::Verdict::Proven(crate::api::human_proof::Proven::Policy(p)) => {
            (claimed.clone().unwrap_or(p), true)
        }
        crate::api::human_proof::Verdict::Proven(p) => (p.actor(), true),
        crate::api::human_proof::Verdict::Unproven => match claimed.clone() {
            Some(name) => (name, false),
            None => {
                tracing::warn!(
                    approval = %id,
                    "[email] approve refused: no X-Amux-Approver. Absence used to mean 'human' and \
                     that is the AUTOD-48 bypass — a worker produces an absence at will"
                );
                return err(
                    StatusCode::FORBIDDEN,
                    json!({
                        "error": "approval must NAME its approver: send X-Amux-Approver: <who>. \
                                  Absence used to be read as 'a human at the dashboard', which a \
                                  worker can produce by sending no headers at all (AUTOD-48).",
                        "code": "approver_unidentified",
                        "how_to_fix": {
                            "dashboard": "the Approvals panel sends this automatically — reload if it does not",
                            "curl": "curl -X POST -H 'X-Amux-Approver: <your name>' $AMUX_URL/api/email/approve/<id>",
                            "note": "this names you in the send-audit ledger; it is not a password",
                        },
                    }),
                );
            }
        },
    };
    let home = ctx.client.home().to_path_buf();
    // CREATOR CHECK BEFORE CONSUME (AUTOD-48 follow-up). This used to run
    // AFTER, and my own comment argued that was the safe direction. It was not:
    // `consume` is the one-shot rename, so reading the doc to learn the creator
    // DESTROYED the draft the check refused.
    //
    // What that cost, from proseware's bisect: any lane could delete any pending
    // draft, because `GET /api/email/approvals` hands every caller the id AND
    // the creating session — name that session back at the server and the draft
    // is gone. And the legitimate failure was worse than the abuse: a lane that
    // self-approved ONCE, the exact mistake this gate exists to catch,
    // permanently destroyed the message a human was supposed to review.
    //
    // The retry worry that motivated the old order does not survive contact
    // with it. The approver is a NAME, not a secret, so an attacker never
    // needed to retry against one pending row; they could always create their
    // own. I traded a real destructive defect for a guess about an attack that
    // the design already conceded.
    if let Some(pending) = crate::api::email_approval::peek(&home, &id) {
        let creator = pending.get("session").and_then(Value::as_str).unwrap_or("");
        // An app never decides, and a scoped member decides only for the
        // workers in its scope (governance PR 6). Checked before consume: a
        // refusal must not destroy what it refuses.
        if let crate::api::email_scope::Gate::Refuse(why) = crate::api::email_scope::gate(&caller, "approve", creator) {
            email_log(
                ctx.client.home(),
                json!({ "endpoint": "approve", "blocked": why, "approval_id": id, "session": creator,
                        "caller": caller.actor(), "approver_verified": approver_verified }),
            );
            return crate::api::email_scope::refusal("approve", why);
        }
        if let Some(r) = crate::api::approval_cards::duties("email", &id, &headers) {
            return r;
        }
        if !creator.is_empty() && approver.eq_ignore_ascii_case(creator) {
            tracing::warn!(
                session = %creator, approver = %approver, approval = %id,
                "[email] approve refused: the approver names the REQUESTING lane (AUTOD-48 v5) \
                 — the draft is left PENDING, a refusal must not destroy what it refuses"
            );
            // AUDIT THE REFUSAL. It previously wrote nothing, so the only trace
            // of a destroyed draft was its original freeze — a draft that
            // existed and died left no row at all.
            email_log(
                ctx.client.home(),
                json!({
                    "endpoint": "approve", "blocked": "creator_cannot_approve",
                    "approval_id": id, "session": creator, "approver_claimed": approver,
                    "approver_verified": approver_verified,
                }),
            );
            return err(
                StatusCode::FORBIDDEN,
                json!({
                    "error": format!(
                        "'{approver}' requested this send, so it cannot also approve it. The \
                         draft is STILL PENDING — surface the preview to a human."
                    ),
                    "code": "creator_cannot_approve",
                }),
            );
        }
    }
    // THE WORDS THE APPROVER SAW. The worker that queued a draft may edit it
    // until it is approved (edit_approval), so an Approve that names the
    // revision it was looking at is refused when the draft has moved on, and
    // the draft stays pending. Without `rev` (a curl, the scheduled-send job)
    // the current draft is released as before.
    let expect_rev = body.as_ref().and_then(|Json(v)| v.get("rev").and_then(Value::as_u64));
    if let (Some(want), Some(pending)) = (expect_rev, crate::api::email_approval::peek(&home, &id)) {
        let now = crate::api::email_approval::revision(&pending);
        if now != want {
            return stale_approval(&home, &id, want, now, &approver);
        }
    }
    // A REPEAT NEEDS THE OWNER'S OWN WORD (AF-1812, owner 2026-12-11: "refuses
    // a near-duplicate unless the owner overrides it. resend_reason from a
    // worker should not be enough"). A worker's resend_reason now only parks
    // the repeat with what it repeats; releasing it takes override_duplicate
    // in the approve itself. A standing policy never overrides one; the
    // scheduled release carries the override given when it was scheduled.
    let overridden = body.as_ref().and_then(|Json(v)| v.get("override_duplicate")).and_then(Value::as_bool) == Some(true)
        || crate::api::org::policy_actor(&headers) == Some("policy:scheduled-send");
    if !overridden {
        if let Some(pending) = crate::api::email_approval::peek(&home, &id) {
            let repeats = pending.pointer("/preview/repeats").and_then(Value::as_array).cloned().unwrap_or_default();
            if !repeats.is_empty() {
                tracing::warn!(approval = %id, approver = %approver, repeats = repeats.len(), measured = true,
                    n_considered = repeats.len(), verdict = "email_approve_repeat_needs_override",
                    "[email] approve refused: the draft repeats a send, and the approve did not override it (AF-1812)");
                email_log(&home, json!({ "endpoint": "approve", "blocked": "repeat_needs_override",
                    "approval_id": id, "approver_claimed": approver, "repeats": repeats.len() }));
                return err(StatusCode::CONFLICT, json!({
                    "error": "this draft repeats a send that already went to the same person. Nothing was sent.",
                    "code": "repeat_needs_override",
                    "repeats": repeats,
                    "how": "approve again with override_duplicate: true to send it anyway",
                    "approval_id": id,
                }));
            }
        }
    }
    // SCHEDULE INSTEAD OF SEND (owner, 2026-11-08: "when i approve outbound
    // email there should be another button to schedule for a date/time"). The
    // same checks above apply; the draft stays pending with the human's
    // decision on it, and the scheduled-send job releases it through this
    // endpoint when the time comes.
    let send_at = body.as_ref().and_then(|Json(v)| v.get("send_at").and_then(Value::as_f64));
    if let Some(send_at) = send_at {
        let edit = body
            .as_ref()
            .and_then(|Json(v)| v.get("body").and_then(Value::as_str))
            .filter(|b| !b.trim().is_empty());
        return match crate::api::email_approval::schedule(&home, &id, send_at, &approver, edit, expect_rev) {
            Ok(doc) => {
                if let Some(e) = edit {
                    let before = doc.get("payload").and_then(|p| p.get("body")).and_then(Value::as_str).unwrap_or("");
                    crate::api::edit_feedback::note(doc.get("session").and_then(Value::as_str).unwrap_or(""), "email", &id, before, e);
                }
                stage_decision(&id, &doc, edit.map(str::to_string));
                crate::api::approval_cards::resolved("email", &id, "approved", &approver,
                    Some(format!("scheduled to send at {send_at}"))).await;
                email_log(
                    ctx.client.home(),
                    json!({
                        "endpoint": "approve", "scheduled": true, "approval_id": id,
                        "send_at": send_at, "approved_by": approver, "approver_verified": approver_verified,
                        "approver_edited": edit.is_some(),
                        "session": doc.get("session").cloned().unwrap_or(Value::Null),
                    }),
                );
                Json(json!({
                    "ok": true, "scheduled": true, "delivered": false, "approval_id": id,
                    "send_at": send_at,
                    "sent_for_session": doc.get("session").cloned().unwrap_or(Value::Null),
                }))
                .into_response()
            }
            Err(e) => err(StatusCode::BAD_REQUEST, json!({ "error": e, "approval_id": id })),
        };
    }
    let scheduled_for = crate::api::email_approval::peek(&home, &id)
        .and_then(|d| d.get("scheduled").and_then(|s| s.get("send_at")).and_then(Value::as_f64));
    let doc = match crate::api::email_approval::consume(&home, &id) {
        // An edit can land between the check above and this claim.
        crate::api::email_approval::Consume::Ready(d)
            if expect_rev.is_some_and(|w| w != crate::api::email_approval::revision(&d)) =>
        {
            crate::api::email_approval::unconsume(&home, &id);
            return stale_approval(&home, &id, expect_rev.unwrap_or(0),
                crate::api::email_approval::revision(&d), &approver);
        }
        crate::api::email_approval::Consume::Ready(d) => d,
        crate::api::email_approval::Consume::Expired => {
            return err(
                StatusCode::GONE,
                json!({ "error": "approval expired under the TTL of its kind; the worker must request the send again" }),
            )
        }
        crate::api::email_approval::Consume::Gone => {
            // DO NOT ENUMERATE OUTCOMES THE SERVER CANNOT DISTINGUISH
            // (AUTOD-48 follow-up). This said "already approved, expired, or
            // never existed", and the first branch EXCULPATES: an auditor reads
            // it and concludes a human released the draft. That is the same
            // family as the `approved_by: "dashboard"` inference this endpoint
            // was just fixed for — a message asserting something the server
            // does not know.
            //
            // The directory DOES know, because consumed and expired files are
            // renamed rather than deleted, so say which when it can be read and
            // say nothing when it cannot.
            let fate = crate::api::email_approval::fate(&home, &id);
            return err(StatusCode::NOT_FOUND, json!({ "error": fate }));
        }
    };
    let mut payload = doc.get("payload").cloned().unwrap_or_else(|| json!({}));
    // THE HUMAN'S EDIT, APPLIED AND RECORDED. Only `body` is editable: the
    // recipient, subject and attachments are what the gate is protecting, and
    // an approver who wants a different recipient is asking for a different
    // message rather than an edit of this one.
    let edited_body = body
        .and_then(|Json(v)| v.get("body").and_then(Value::as_str).map(str::to_string))
        .filter(|b| !b.trim().is_empty());
    stage_decision(&id, &doc, edited_body.clone());
    let mut approver_edited = false;
    if let Some(edited) = edited_body {
        let before = payload
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if edited != before {
            approver_edited = true;
            let worker = doc.get("session").and_then(Value::as_str).unwrap_or("");
            crate::api::edit_feedback::note(worker, "email", &id, &before, &edited);
            tracing::warn!(
                approval = %id, approver = %approver,
                before_bytes = before.len(), after_bytes = edited.len(),
                measured = true, n_considered = 1,
                verdict = "approval_body_edited",
                "[email] the approver rewrote the held draft before releasing it"
            );
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("body".into(), json!(edited));
            }
            // The record keeps the words that went out, and the draft beside
            // them. It kept only the draft, so Outbound showed an edited email
            // as sent with the text the owner had replaced (2026-12-23).
            crate::api::email_approval::keep_owner_edit(&home, &id, &before, &edited, &approver);
        }
    }
    let session = doc
        .get("session")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let endpoint = doc
        .get("endpoint")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let p = |k: &str| {
        payload
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    // AMUX-4974: see `resolved_envelope`. `p` reads the FROZEN PAYLOAD, and a
    // reply's payload has no recipient or subject.
    let include_sig = payload.get("signature") != Some(&Value::Bool(false));
    let attachments = match parse_attachments(&payload) {
        Ok(a) => a,
        Err(e) => {
            crate::api::email_approval::reopen_after_failed_send(&home, &id, &e);
            return err(StatusCode::BAD_REQUEST, json!({ "error": e, "approval_id": id }));
        }
    };
    // A draft frozen before default_from existed carries an empty `from`; the
    // only connected account is the one it would have gone out from.
    let from = default_from(&ctx.client.connected_accounts(), p("from"));
    // A draft held from a file mailbox is never released: that mailbox cannot
    // send. It stays held, so its owner can still read or copy it.
    if !ctx.client.connected_accounts().contains(&from)
        && crate::integrations::local_mailbox::accounts(ctx.client.home()).contains(&from)
    {
        tracing::warn!(approval = %id, from = %from, measured = true, n_considered = 1, verdict = "email_draft_only_release_refused",
            "[email] a draft held from a file mailbox was approved; that mailbox cannot send, nothing went out");
        crate::api::email_approval::reopen_after_failed_send(&home, &id, "a file mailbox cannot send");
        return err(StatusCode::CONFLICT, json!({
            "error": format!("{from} is a mailbox amux only reads: nothing was sent. Copy the draft into your own mail to send it."),
            "code": "draft_only_mailbox", "approval_id": id, "delivered": false,
        }));
    }
    let res = match endpoint.as_str() {
        "send" => {
            ctx.client
                .compose_send_with_headers(
                    &from,
                    &p("to"),
                    &p("subject"),
                    &p("body"),
                    &p("cc"),
                    "",
                    "",
                    "",
                    include_sig,
                    &attachments,
                    &crate::api::crm_email::unsubscribe_headers(&p("crm_touch_id"), &from),
                )
                .await
        }
        "reply" => {
            let reply_all = payload.get("reply_all").map(truthy).unwrap_or(false);
            let allow_self = payload.get("allow_self").map(truthy).unwrap_or(false);
            ctx.client
                .reply_send_cc(
                    &from,
                    &p("message_id"),
                    &p("body"),
                    include_sig,
                    reply_all,
                    allow_self,
                    &attachments,
                    &p("cc"),
                )
                .await
        }
        other => {
            let e = format!("frozen approval has unknown endpoint {other:?}");
            crate::api::email_approval::reopen_after_failed_send(&home, &id, &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e }));
        }
    };
    report_outcome(
        &ctx.registry,
        &res.as_ref().map(|_| ()).map_err(Clone::clone),
    );
    match res {
        // Same classification as every other path (AMUX-3809): a revoked token is
        // a refusal here too. `approval_id` is merged in so the caller keeps the
        // handle it needs to retry.
        Err(e) => {
            // The handle in the error is only worth retrying if the approval is
            // pending again; `reopened` says whether it is.
            // Only an answer from Gmail proves nothing left. A transport error
            // (timeout, dropped connection) may have sent it, so that approval
            // stays released rather than risk a second copy to the recipient.
            let lower = e.to_ascii_lowercase();
            let maybe_sent = ["timed out", "timeout", "error sending request", "connection", "broken pipe", "reset by peer"]
                .iter()
                .any(|m| lower.contains(m));
            let reopened = if maybe_sent {
                tracing::warn!(approval = %id, measured = true, n_considered = 1,
                    verdict = "email_approval_send_outcome_unknown",
                    "[email] the release failed in transit; it may have sent, so it stays released: {e}");
                false
            } else {
                crate::api::email_approval::reopen_after_failed_send(&home, &id, &e)
            };
            email_err_with(&e, json!({ "approval_id": id, "reopened": reopened }))
        }
        Ok(res) => {
            crate::api::approval_cards::resolved("email", &id, "approved", &approver, None).await;
            // The owner's release approves the CRM touch this email carries out.
            crate::api::crm_email::sent(ctx.crm_store.as_ref(), &p("crm_touch_id"), &endpoint, &res, Some(&approver), &from).await;
            // The audit answers "who approved this", not only "which worker
            // sent it" (proseware's point 5). The approver is the dashboard
            // origin; the SESSION on the row stays the worker that authored
            // the draft, so both halves of the story are on one row.
            email_log(
                ctx.client.home(),
                json!({
                    "endpoint": endpoint, "via": "gmail", "approved": true,
                    "approval_id": id,
                    "crm_touch": Some(p("crm_touch_id")).filter(|t| !t.trim().is_empty()),
                    // The CLAIM, verbatim. Never "dashboard (no worker origin)",
                    // which was an inference from an absence and was false in
                    // AUTOD-48's specimen. `approver_verified` says plainly that
                    // nothing here proved it, so a forensic reader weighs it as
                    // a claim rather than a finding.
                    "approved_by": approver,
                    "approver_verified": approver_verified,
                    // AN EDITED RELEASE IS NOT THE DRAFT THE WORKER WROTE
                    // (AMUX-5021). The ledger's whole job is that a reader can
                    // tell what actually left; without this the body_preview
                    // below would attribute the approver's words to the lane.
                    "approver_edited": approver_edited,
                    "scheduled_for": scheduled_for,
                    "from": from,
                    "to": resolved_envelope(&res, "to", &p("to")),
                    "cc": resolved_envelope(&res, "cc", &p("cc")),
                    "subject": resolved_envelope(&res, "subject", &p("subject")),
                    "body_chars": p("body").chars().count(),
                    "body_preview": p("body").chars().take(240).collect::<String>(),
                    "id": res.get("id").cloned().unwrap_or(Value::Null),
                    "thread_id": res.get("thread_id").cloned().unwrap_or(Value::Null),
                    "session": session,
                }),
            );
            Json(json!({
                "ok": true, "delivered": true, "delivered_reason": "departed",
                "approved": true, "approval_id": id,
                "sent_for_session": session,
                "id": res.get("id").cloned().unwrap_or(Value::Null),
                "thread_id": res.get("thread_id").cloned().unwrap_or(Value::Null),
                "to": res.get("to").cloned().unwrap_or(Value::Null),
            }))
            .into_response()
        }
    }
}

/// 409 for an Approve that named a revision the draft no longer has. The draft
/// stays pending; the approver reloads and decides on the current words.
fn stale_approval(home: &std::path::Path, id: &str, saw: u64, now: u64, approver: &str) -> Response {
    tracing::warn!(approval = %id, saw, now, approver = %approver, measured = true, n_considered = 1,
        verdict = "email_approve_stale_revision",
        "[email] approve refused: the worker edited the draft after the approver opened it");
    email_log(home, json!({ "endpoint": "approve", "blocked": "draft_edited_since_viewed",
        "approval_id": id, "rev_seen": saw, "rev_now": now, "approver_claimed": approver }));
    err(
        StatusCode::CONFLICT,
        json!({
            "error": "the worker edited this draft after you opened it. Nothing was sent; reload to see the new words.",
            "code": "draft_edited_since_viewed",
            "rev_seen": saw,
            "rev": now,
            "approval_id": id,
        }),
    )
}

/// POST /api/email/approvals/{id}/edit — the lane that queued a held email
/// rewrites its body before it is approved (owner, 2026-12-02). Body:
/// `{"body": "<the whole new body>"}`.
///
/// Only that lane may: another worker's draft is not its to change, a
/// published app never decides held mail, and the owner edits as part of
/// Approve. The draft stays pending, and an Approve made on the earlier words
/// is refused (`draft_edited_since_viewed`), so nothing the owner has not seen
/// goes out under their approval.
pub async fn edit_approval(
    Extension(ctx): Extension<Arc<EmailCtx>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let home = ctx.client.home().to_path_buf();
    let field = |k: &str| {
        body.as_ref()
            .and_then(|Json(v)| v.get(k).and_then(Value::as_str))
            .map(str::to_string)
            .filter(|v| !v.trim().is_empty())
    };
    let new_body = field("body");
    let new_subject = field("subject");
    let as_new = body.as_ref().and_then(|Json(v)| v.get("as_new")).map(truthy).unwrap_or(false);
    if new_body.is_none() && new_subject.is_none() && !as_new {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "send {\"body\": \"<the whole new body>\"}, {\"subject\": \"...\"}, or both; \
                              {\"as_new\": true, \"subject\": \"...\"} turns a held reply into a new email. \
                              To drop the draft instead, POST /api/email/approvals/<id>/withdraw.",
                    "code": "body_required" }),
        );
    }
    let creator = crate::api::email_approval::peek(&home, &id)
        .and_then(|d| d.get("session").and_then(Value::as_str).map(str::to_string));
    let Some(creator) = creator else {
        return err(StatusCode::NOT_FOUND, json!({ "error": crate::api::email_approval::fate(&home, &id) }));
    };
    let caller = crate::api::email_scope::resolve(&headers);
    let by = match &caller {
        crate::api::email_scope::Caller::Worker(lane) if lane.eq_ignore_ascii_case(&creator) => lane.clone(),
        _ => {
            email_log(&home, json!({ "endpoint": "edit", "blocked": "not_the_drafting_worker",
                "approval_id": id, "session": creator, "caller": caller.actor() }));
            return err(
                StatusCode::FORBIDDEN,
                json!({
                    "error": format!("only '{creator}', the worker that queued this draft, can edit it here"),
                    "code": "not_the_drafting_worker",
                    "how_to_fix": "the owner edits a held draft from the approval banner (Edit, then Approve); \
                                   a worker edits only drafts it queued, sending its own X-Amux-Session",
                }),
            );
        }
    };
    let change = crate::api::email_approval::Change {
        body: new_body.as_deref(),
        subject: new_subject.as_deref(),
        as_new,
    };
    match crate::api::email_approval::edit_draft(&home, &id, &by, change) {
        crate::api::email_approval::Edit::Done { rev, unchanged, before_bytes, after_bytes } => {
            if !unchanged {
                email_log(&home, json!({ "endpoint": "edit", "approval_id": id, "session": creator,
                    "edited_by": by, "rev": rev, "before_bytes": before_bytes, "after_bytes": after_bytes,
                    "subject": new_subject, "as_new": as_new }));
            }
            Json(json!({
                "ok": true, "approval_id": id, "rev": rev, "unchanged": unchanged,
                "delivered": false, "delivered_reason": "parked",
                "note": "the draft is still waiting for approval; the owner now sees the new body",
            }))
            .into_response()
        }
        crate::api::email_approval::Edit::Scheduled => err(
            StatusCode::CONFLICT,
            json!({ "error": "the owner already approved this draft for a scheduled send, so its words are decided. \
                              Ask the owner, or discard it and queue a new one.",
                    "code": "already_scheduled" }),
        ),
        crate::api::email_approval::Edit::Gone(fate) => err(StatusCode::NOT_FOUND, json!({ "error": fate })),
        crate::api::email_approval::Edit::Invalid { code, error } => {
            err(StatusCode::BAD_REQUEST, json!({ "error": error, "code": code }))
        }
    }
}

/// POST /api/email/approvals/{id}/withdraw: the lane that parked a held email
/// takes it back before anyone decides it (owner rule, 2026-12-09).
///
/// Only that lane, identified by its X-Amux-Session, and only while the draft
/// is pending and not yet scheduled by the owner. Everyone else gets 403: the
/// owner discards with POST /api/email/reject/{id}, which stays theirs. The
/// record is kept, marked withdrawn by the lane, and the Outbound feed shows
/// it as withdrawn.
pub async fn withdraw_approval(
    Extension(ctx): Extension<Arc<EmailCtx>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let home = ctx.client.home().to_path_buf();
    let caller = crate::api::email_scope::resolve(&headers);
    let refuse = |code: &'static str, error: String, creator: &str| {
        email_log(&home, json!({ "endpoint": "withdraw", "blocked": code, "approval_id": id,
            "session": creator, "caller": caller.actor() }));
        tracing::warn!(approval = %id, caller = %caller.actor(), code, measured = true, n_considered = 1,
            verdict = "email_withdraw_refused", "[email] a held-email withdraw was refused");
        err(StatusCode::FORBIDDEN, json!({
            "ok": false, "code": code, "error": error,
            "how_to_fix": "a held email is withdrawn only by the worker that parked it, sending its own \
                           X-Amux-Session; the owner discards with POST /api/email/reject/<id>",
        }))
    };
    let crate::api::email_scope::Caller::Worker(lane) = &caller else {
        return refuse("not_a_worker", "withdraw is for the worker that parked this draft; \
            the owner discards from the approval banner".into(), "");
    };
    match crate::api::email_approval::withdraw(&home, &id, lane) {
        crate::api::email_approval::Withdraw::Done(doc) => {
            let pv = doc.get("preview").cloned().unwrap_or(Value::Null);
            email_log(&home, json!({
                "endpoint": "withdraw", "approval_id": id, "session": lane, "withdrawn_by": lane,
                "withdrawn_endpoint": doc.get("endpoint").cloned().unwrap_or(Value::Null),
                "to": pv.get("to").cloned().unwrap_or(Value::Null),
                "subject": pv.get("subject").cloned().unwrap_or(Value::Null),
            }));
            crate::api::approval_cards::resolved("email", &id, "rejected", lane,
                Some("withdrawn by the lane that parked it".into())).await;
            Json(json!({
                "ok": true, "approval_id": id, "withdrawn": true, "withdrawn_by": lane,
                "delivered": false, "delivered_reason": "withdrawn",
                "note": "the draft was withdrawn and never sent; its record is kept",
            }))
            .into_response()
        }
        crate::api::email_approval::Withdraw::NotYours(creator) => refuse(
            "not_your_draft",
            format!("only '{creator}', the worker that parked this draft, can withdraw it"),
            &creator,
        ),
        crate::api::email_approval::Withdraw::Scheduled => err(
            StatusCode::CONFLICT,
            json!({ "error": "the owner already approved this draft for a scheduled send; that decision is theirs. Ask the owner.",
                    "code": "already_scheduled" }),
        ),
        crate::api::email_approval::Withdraw::Gone(fate) => err(StatusCode::NOT_FOUND, json!({ "error": fate, "code": "not_pending" })),
    }
}

/// GET /api/email/approvals — pending approvals for the dashboard / a
/// human's curl. Previews only; the frozen payload stays server-side.
///
/// `pending` is what still needs a decision. A draft the human approved for a
/// later time is in `scheduled`, soonest first (owner, 2026-11-09: "When an
/// email is approved -> scheduled it shouldnt be in the scheduled thing
/// anymore but we should be able to see the scheduled list").
pub async fn list_approvals(Extension(ctx): Extension<Arc<EmailCtx>>, headers: HeaderMap) -> Response {
    // SCOPED TO THE CALLER (governance PR 6). This handed every caller every
    // pending id and the worker that queued it.
    let caller = crate::api::email_scope::resolve(&headers);
    if matches!(caller, crate::api::email_scope::Caller::App(_) | crate::api::email_scope::Caller::Unproven) {
        if let crate::api::email_scope::Gate::Refuse(why) = crate::api::email_scope::gate(&caller, "list", "") {
            return crate::api::email_scope::refusal("list", why);
        }
    }
    let visible = |d: &Value| -> bool {
        let creator = d.get("session").and_then(Value::as_str).unwrap_or("");
        match caller {
            // Counted once per call above, not once per draft.
            crate::api::email_scope::Caller::App(_) | crate::api::email_scope::Caller::Unproven => true,
            _ => !matches!(crate::api::email_scope::gate(&caller, "list", creator), crate::api::email_scope::Gate::Refuse(_)),
        }
    };
    let (mut scheduled, pending): (Vec<Value>, Vec<Value>) =
        crate::api::email_approval::list_pending(ctx.client.home())
            .into_iter()
            .filter(visible)
            .partition(crate::api::email_approval::is_scheduled);
    let at = |d: &Value| d["scheduled"]["send_at"].as_f64().unwrap_or(0.0);
    scheduled.sort_by(|a, b| at(a).partial_cmp(&at(b)).unwrap_or(std::cmp::Ordering::Equal));
    Json(json!({
        "pending": pending,
        "scheduled": scheduled,
        "approve_with": "POST /api/email/approve/<id> from a human context (no worker origin header)",
    }))
    .into_response()
}

// ---- GET /api/email/inbox -------------------------------------------------

pub async fn inbox(
    Extension(ctx): Extension<Arc<EmailCtx>>,
    Query(qs): Query<HashMap<String, String>>,
) -> Response {
    let account_filter = qs.get("account").cloned().unwrap_or_default();
    let count: usize = qs
        .get("count")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20)
        .min(500);
    let lookback_days: f64 = qs.get("days").and_then(|v| v.parse().ok()).unwrap_or(7.0);
    let envelope = matches!(
        qs.get("envelope").map(String::as_str),
        Some("1") | Some("true") | Some("yes")
    );
    // AF-704: opaque Gmail cursor, only meaningful against the SAME account
    // and query that produced it (see inbox_messages' own doc comment) — so
    // it only makes sense paired with `account`, never against the unified,
    // multi-account fan-out below.
    let page_token = qs.get("page_token").cloned().filter(|s| !s.is_empty());
    if page_token.is_some() && account_filter.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            json!({
                "error": "page_token requires account",
                "why": "the token is a single Gmail account's opaque cursor; the unified \
                        inbox merges and re-sorts multiple accounts per call, so there is \
                        no single cursor a combined page could resume from.",
            }),
        );
    }
    let reply_shape =
        |msgs: Vec<Value>, truncated: bool, next_page_token: Option<String>| -> Response {
            if envelope {
                Json(json!({
                    "messages": msgs, "returned": msgs.len(),
                    "truncated": truncated, "window_days": lookback_days,
                    "next_page_token": next_page_token,
                }))
                .into_response()
            } else {
                Json(Value::Array(msgs)).into_response()
            }
        };
    let connected = ctx.client.connected_accounts();
    // A file mailbox (integrations/local_mailbox.rs) answers beside Gmail.
    let local_home = ctx.client.home().to_path_buf();
    let local_accounts = crate::integrations::local_mailbox::accounts(&local_home);
    if !account_filter.is_empty() && local_accounts.contains(&account_filter) && !connected.contains(&account_filter) {
        let msgs = crate::integrations::local_mailbox::inbox(&local_home, &account_filter, count, lookback_days);
        return reply_shape(msgs, false, None);
    }
    if account_filter.is_empty() && connected.is_empty() && !local_accounts.is_empty() {
        return reply_shape(crate::integrations::local_mailbox::inbox(&local_home, "", count, lookback_days), false, None);
    }
    if !account_filter.is_empty() && connected.contains(&account_filter) {
        let res = ctx
            .client
            .inbox_messages(
                &account_filter,
                count,
                "",
                lookback_days,
                page_token.as_deref(),
            )
            .await;
        report_outcome(
            &ctx.registry,
            &res.as_ref().map(|_| ()).map_err(Clone::clone),
        );
        return match res {
            Err(e) => email_err(&e),
            Ok(v) => reply_shape(
                v.get("messages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                v.get("truncated").and_then(Value::as_bool).unwrap_or(false),
                v.get("next_page_token")
                    .and_then(Value::as_str)
                    .map(String::from),
            ),
        };
    }
    if account_filter.is_empty() && !connected.is_empty() {
        // Parallel fan-out over connected accounts (the Python 504 fix):
        // each bounded so one wedged token can't hang the unified inbox.
        let futs = connected.iter().map(|a| {
            let client = ctx.client.clone();
            let a = a.clone();
            async move {
                tokio::time::timeout(
                    std::time::Duration::from_secs(20),
                    client.inbox_messages(&a, count, "", lookback_days, None),
                )
                .await
                .ok()
                .and_then(Result::ok)
            }
        });
        let results = futures::future::join_all(futs).await;
        let mut msgs: Vec<Value> = Vec::new();
        let mut any_trunc = false;
        let mut any_ok = false;
        for r in results.into_iter().flatten() {
            any_ok = true;
            if let Some(m) = r.get("messages").and_then(Value::as_array) {
                msgs.extend(m.iter().cloned());
            }
            if r.get("truncated").and_then(Value::as_bool).unwrap_or(false) {
                any_trunc = true;
            }
        }
        if any_ok {
            ctx.registry.set("email", IntegrationState::Available);
        }
        msgs.extend(crate::integrations::local_mailbox::inbox(&local_home, "", count, lookback_days));
        // Newest first; an unparseable date sinks, never errors.
        msgs.sort_by(|a, b| {
            recv_ts(b)
                .partial_cmp(&recv_ts(a))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        if msgs.len() > count {
            any_trunc = true;
        }
        msgs.truncate(count);
        return reply_shape(msgs, any_trunc, None);
    }
    applescript_not_ported(&account_filter)
}

fn recv_ts(m: &Value) -> f64 {
    m.get("date")
        .and_then(Value::as_str)
        .and_then(|d| chrono::DateTime::parse_from_rfc2822(d).ok())
        .map(|dt| dt.timestamp() as f64)
        .unwrap_or(0.0)
}

// ---- GET /api/email/search ------------------------------------------------

/// GET /api/email/message/{id} — read ONE message by its RFC822 Message-ID (the
/// `message_id` returned by /inbox and /search). The global CLAUDE.md documented
/// this endpoint, but the cutover never ported it, so a worker following the docs
/// got a bare `{"error":"not found"}` (proseware, 2026-08-18). Resolves the id via
/// a Gmail `rfc822msgid:` search across the connected accounts (or `?account=` to
/// target one) and returns the full message in the same shape /inbox yields.
pub async fn message(
    Extension(ctx): Extension<Arc<EmailCtx>>,
    Path(id): Path<String>,
    Query(qs): Query<HashMap<String, String>>,
) -> Response {
    let id = id
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim()
        .to_string();
    if id.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "message id required" }),
        );
    }
    let account = qs
        .get("account")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let explicit_account = !account.is_empty();
    if let Some(m) = crate::integrations::local_mailbox::message(ctx.client.home(), &id) {
        return Json(m).into_response();
    }
    let connected = ctx.client.connected_accounts();
    let accounts: Vec<String> = if !account.is_empty() {
        if !connected.contains(&account) {
            return err(
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("account {account} is not connected"), "connected": connected }),
            );
        }
        vec![account]
    } else {
        connected.clone()
    };
    if accounts.is_empty() {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": "no connected Gmail accounts" }),
        );
    }
    // Resolve the RFC822 id to a gmail message id, then fetch format=full so the
    // FULL body + attachments come back — not the list-path snippet (AMUX-3354,
    // proseware: the snippet path truncated bodies and hid attachments).
    //
    // SERVE THE SENT COPY WHEN WE SENT IT (GT-59). A cross-account send
    // (info@ -> owner@) stores TWO objects with one Message-ID, and Gmail's
    // DELIVERY pipeline rewrites the recipient copy's text/plain part —
    // measured on the 2026-08-20 RB2B digest and reproduced with a controlled
    // probe: the sent copy read 120 lines / 44 blanks, the delivered copy 87
    // lines / 0 blanks, newlines collapsed and rewrapped. The account loop
    // used to return whichever copy matched first, which for our own outbound
    // mail was the MANGLED delivered copy — so "read back what was actually
    // sent" audited Gmail's rewrite and filed a bug against our composer
    // (GT-59 did exactly that; the composer was verbatim all along). When the
    // found copy's From is one of OUR connected accounts and a copy exists in
    // that account, serve THAT one — the bytes we actually handed Gmail. The
    // response's `copy` field names which one was served, so forensics can
    // see the discriminator instead of inferring it (rule 4). An explicit
    // ?account= always wins and is labelled honestly.
    for acct in &accounts {
        if let Some(meta) = ctx.client.find_message_by_rfc822(acct, &id).await {
            if let Some(gmail_id) = meta.get("id").and_then(Value::as_str) {
                return match ctx.client.get_message_full(acct, gmail_id).await {
                    Ok(mut full) => {
                        let from = full.get("from").and_then(Value::as_str).unwrap_or("");
                        let from_acct = connected
                            .iter()
                            .find(|a| from.to_lowercase().contains(&a.to_lowercase()))
                            .cloned();
                        let explicit = explicit_account;
                        match from_acct {
                            Some(fa) if fa != *acct && !explicit => {
                                // Our own outbound mail, found via the recipient
                                // copy: re-resolve in the sending account.
                                if let Some(smeta) =
                                    ctx.client.find_message_by_rfc822(&fa, &id).await
                                {
                                    if let Some(sid) = smeta.get("id").and_then(Value::as_str) {
                                        if let Ok(mut sent) =
                                            ctx.client.get_message_full(&fa, sid).await
                                        {
                                            sent["copy"] = json!("sent");
                                            sent["delivered_copy_account"] = json!(acct);
                                            return Json(sent).into_response();
                                        }
                                    }
                                }
                                full["copy"] = json!("delivered");
                                Json(full).into_response()
                            }
                            Some(fa) if fa == *acct => {
                                full["copy"] = json!("sent");
                                Json(full).into_response()
                            }
                            _ => {
                                full["copy"] = json!("delivered");
                                Json(full).into_response()
                            }
                        }
                    }
                    Err(e) => email_err(&e),
                };
            }
        }
    }
    err(
        StatusCode::NOT_FOUND,
        json!({
            "error": "message not found",
            "id": id,
            "searched_accounts": accounts,
            "hint": "the id is the RFC822 Message-ID from /inbox or /search (e.g. <...@host>), not the gmail short id; pass ?account=<email> to target one mailbox",
        }),
    )
}

/// GET /api/email/message/{id}/attachments/{attachment_id} — download one
/// attachment's raw bytes (AMUX-3354/proseware). `{id}` is the RFC822 Message-ID,
/// `{attachment_id}` the Gmail attachmentId from the message's attachments list.
/// `?filename=` and `?content_type=` set the download headers.
pub async fn message_attachment(
    Extension(ctx): Extension<Arc<EmailCtx>>,
    Path((id, attachment_id)): Path<(String, String)>,
    Query(qs): Query<HashMap<String, String>>,
) -> Response {
    let id = id
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim()
        .to_string();
    let account = qs
        .get("account")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let connected = ctx.client.connected_accounts();
    let accounts: Vec<String> = if !account.is_empty() {
        if !connected.contains(&account) {
            return err(
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("account {account} is not connected") }),
            );
        }
        vec![account]
    } else {
        connected.clone()
    };
    for acct in &accounts {
        if let Some(meta) = ctx.client.find_message_by_rfc822(acct, &id).await {
            if let Some(gid) = meta.get("id").and_then(Value::as_str) {
                return match ctx.client.get_attachment(acct, gid, &attachment_id).await {
                    Ok(bytes) => {
                        let fname = qs
                            .get("filename")
                            .map(String::as_str)
                            .unwrap_or("attachment")
                            .replace(['"', '\r', '\n'], "");
                        let ct = qs
                            .get("content_type")
                            .map(String::as_str)
                            .unwrap_or("application/octet-stream")
                            .to_string();
                        (
                            [
                                (axum::http::header::CONTENT_TYPE, ct),
                                (
                                    axum::http::header::CONTENT_DISPOSITION,
                                    format!("attachment; filename=\"{fname}\""),
                                ),
                            ],
                            bytes,
                        )
                            .into_response()
                    }
                    Err(e) => email_err(&e),
                };
            }
        }
    }
    err(
        StatusCode::NOT_FOUND,
        json!({ "error": "message not found", "id": id }),
    )
}

pub async fn search(
    Extension(ctx): Extension<Arc<EmailCtx>>,
    Query(qs): Query<HashMap<String, String>>,
) -> Response {
    let q = qs
        .get("q")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if q.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "q parameter is required" }),
        );
    }
    let account = qs
        .get("account")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let limit: usize = qs
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20)
        .min(100);
    let days: i64 = qs.get("days").and_then(|v| v.parse().ok()).unwrap_or(30);
    let mailbox = qs
        .get("mailbox")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    // Python `_gmail_query`: mailbox maps to a Gmail operator; `days` is a
    // real filter (it was silently ignored once — kept fixed).
    let mut gq = q.clone();
    let mb = mailbox.to_lowercase();
    if mb == "sent" || mb == "sent mail" {
        gq.push_str(" in:sent");
    } else if mb == "inbox" {
        gq.push_str(" in:inbox");
    } else if !mb.is_empty() && mb != "all" {
        gq.push_str(&format!(" label:{mailbox}"));
    }
    if days > 0 {
        gq.push_str(&format!(" newer_than:{days}d"));
    }
    let gq = gq.trim().to_string();

    let connected = ctx.client.connected_accounts();
    let local_home = ctx.client.home().to_path_buf();
    let local_accounts = crate::integrations::local_mailbox::accounts(&local_home);
    if (!account.is_empty() && local_accounts.contains(&account) && !connected.contains(&account))
        || (account.is_empty() && connected.is_empty() && !local_accounts.is_empty())
    {
        let mut q2 = q.clone();
        if mb == "sent" || mb == "sent mail" {
            q2.push_str(" label:sent");
        }
        return Json(Value::Array(crate::integrations::local_mailbox::search(&local_home, &q2, &account, limit, days))).into_response();
    }
    if !account.is_empty() && connected.contains(&account) {
        let res = ctx
            .client
            .inbox_messages(&account, limit, &gq, 0.0, None)
            .await;
        report_outcome(
            &ctx.registry,
            &res.as_ref().map(|_| ()).map_err(Clone::clone),
        );
        return match res {
            Err(e) => email_err(&e),
            Ok(v) => Json(v.get("messages").cloned().unwrap_or(json!([]))).into_response(),
        };
    }
    if account.is_empty() && !connected.is_empty() {
        let futs = connected.iter().map(|a| {
            let client = ctx.client.clone();
            let (a, gq) = (a.clone(), gq.clone());
            async move { client.inbox_messages(&a, limit, &gq, 0.0, None).await.ok() }
        });
        let results = futures::future::join_all(futs).await;
        let mut merged: Vec<Value> = Vec::new();
        for r in results.into_iter().flatten() {
            if let Some(m) = r.get("messages").and_then(Value::as_array) {
                merged.extend(m.iter().cloned());
            }
        }
        merged.extend(crate::integrations::local_mailbox::search(&local_home, &q, "", limit, days));
        merged.sort_by(|a, b| {
            recv_ts(b)
                .partial_cmp(&recv_ts(a))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        merged.truncate(limit);
        return Json(Value::Array(merged)).into_response();
    }
    applescript_not_ported(&account)
}

/// GET /api/email/approval/{id} — what became of this approval (AF-540).
///
/// A pure read. It answers for a PENDING id, an approved one, a rejected one,
/// an expired one, and an id nothing has ever heard of — because the caller
/// asking is usually a scheduled one that woke up to find its draft gone, and
/// "expired" and "never existed" are the two answers it most needs told apart.
///
/// `fate()` is the same function POST /approve/{id} answers a miss with, so the
/// two cannot drift into telling different stories about one id.
/// AF-1812: what the recipients of a held draft were sent on every channel
/// (recipient_history.rs). The CRM is read through the context's store, or
/// the process-wide one; `measured: false` says when neither could be read.
fn recipient_sends(ctx: &EmailCtx, home: &std::path::Path, recipients: &[String]) -> Value {
    let store = ctx.crm_store.clone().or_else(crate::api::crm_email::store);
    let conn = store.as_ref().and_then(|s| s.read().ok());
    crate::api::recipient_history::sends(home, conn.as_deref(), recipients, crate::api::recipient_history::DAYS)
}

/// AF-1812: what happened to one approval, from the send ledger: every row
/// carrying its id, oldest first, cut to the fields that say who did what and
/// when (never the body). An approval file says only pending or released; the
/// decision, the schedule and the delivery are ledger rows.
fn approval_history(home: &std::path::Path, id: &str) -> Vec<Value> {
    const KEEP: &[&str] = &["ts", "endpoint", "blocked", "approved", "scheduled", "scheduled_for", "send_at",
        "approved_by", "approver_verified", "rejected", "rejected_by", "withdrawn", "withdrawn_by",
        "delivered_reason", "session", "to", "subject", "id", "thread_id"];
    let Ok(content) = std::fs::read_to_string(crate::integrations::email::email_log_path(home)) else {
        return Vec::new();
    };
    content
        .lines()
        .filter(|l| l.contains(id))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|r| r.get("approval_id").and_then(Value::as_str) == Some(id))
        .map(|r| {
            let mut o = serde_json::Map::new();
            for k in KEEP {
                if let Some(v) = r.get(*k).filter(|v| !v.is_null()) {
                    o.insert((*k).to_string(), v.clone());
                }
            }
            Value::Object(o)
        })
        .collect()
}

/// The status a caller acts on, from the file state and the ledger: `sent`
/// (a release with a delivered row), `scheduled`, `approved` (released, no
/// delivery row yet), `withdrawn`, `rejected`, `expired`, `pending`, `unknown`.
/// Returns (status, parked_at, decided_at, decided_by, sent_at, message_id).
fn approval_status(state: &str, history: &[Value]) -> (String, Value, Value, Value, Value, Value) {
    let s = |r: &Value, k: &str| r.get(k).cloned().unwrap_or(Value::Null);
    let parked = history.iter().find(|r| r.get("blocked").and_then(Value::as_str) == Some("approval_required"));
    let sent = history.iter().rev().find(|r| r.get("approved") == Some(&json!(true)) && r.get("blocked").is_none());
    let sched = history.iter().rev().find(|r| r.get("scheduled") == Some(&json!(true)) && r.get("blocked").is_none());
    let refused = history.iter().rev().find(|r| {
        r.get("blocked").is_none() && (r.get("rejected") == Some(&json!(true)) || r.get("withdrawn") == Some(&json!(true)))
    });
    let parked_at = parked.map(|r| s(r, "ts")).unwrap_or(Value::Null);
    let (status, decided) = match state {
        "released" if sent.is_some() => ("sent", sent),
        "released" if sched.is_some() => ("scheduled", sched),
        "released" => ("approved", None),
        "rejected" if refused.is_some_and(|r| r.get("withdrawn") == Some(&json!(true))) => ("withdrawn", refused),
        "rejected" => ("rejected", refused),
        other => (other, None),
    };
    let decided_at = decided.map(|r| s(r, "ts")).unwrap_or(Value::Null);
    let decided_by = decided
        .map(|r| r.get("approved_by").or(r.get("rejected_by")).or(r.get("withdrawn_by")).cloned().unwrap_or(Value::Null))
        .unwrap_or(Value::Null);
    let sent_at = sent.map(|r| s(r, "ts")).unwrap_or(Value::Null);
    let message_id = sent.map(|r| s(r, "id")).unwrap_or(Value::Null);
    (status.to_string(), parked_at, decided_at, decided_by, sent_at, message_id)
}

pub async fn approval_fate(
    Extension(ctx): Extension<Arc<EmailCtx>>,
    Path(id): Path<String>,
) -> Response {
    let home = ctx.client.home();
    let history = approval_history(home, &id);
    // A pending id has no terminal file yet, so `fate()` would give the
    // non-committal answer for the one state the caller can still act on.
    let pending = crate::api::email_approval::list_pending(home)
        .into_iter()
        // `create_approval` writes the id under "id"; `list_pending` passes the
        // doc through untouched apart from age fields. Matching on the wrong key
        // here made a PENDING approval read as "unknown", which is the exact blur
        // this route exists to remove — caught by the pending arm of its own test.
        .find(|a| a.get("id").and_then(Value::as_str) == Some(id.as_str()));
    if let Some(p) = pending {
        let (status, parked_at, ..) = approval_status("pending", &history);
        return Json(json!({
            "ok": true,
            "approval_id": id,
            "state": "pending",
            "status": status,
            "parked_at": parked_at,
            "decided_at": null,
            "sent_at": null,
            "history": history,
            "fate": "this approval is PENDING and has not been released yet",
            "age_s": p.get("age_s").cloned().unwrap_or(json!(null)),
            "expires_in_s": p.get("expires_in_s").cloned().unwrap_or(json!(null)),
            // Present on EVERY arm, or a caller reading `retry_is_safe` gets a
            // silent None on the one state where re-asking would duplicate a
            // live draft — the same absent-key defect AF-538 just fixed next
            // door in this file.
            "retry_is_safe": false,
        }))
        .into_response();
    }
    let fate = crate::api::email_approval::fate(home, &id);
    // The state is DERIVED FROM THE SAME SENTENCE the human reads, so a reader
    // matching on `state` and a reader quoting `fate` can never disagree.
    // RELEASED is the one word that means approved, so it is the one that is
    // matched: it used to be what was left over, and a draft its own worker had
    // WITHDRAWN read `status: approved` (proposal-research, 2026-12-23).
    // Refusals first: the sentence quotes a worker's name, which could hold it.
    let state = if fate.contains("DISCARDED") || fate.contains("WITHDRAWN") {
        "rejected"
    } else if fate.contains("EXPIRED") {
        "expired"
    } else if fate.contains("already RELEASED") {
        "released"
    } else {
        "unknown"
    };
    // `state` keeps the file's four values for the callers matching on it;
    // `status` adds what the ledger knows (AF-1812): sent and when, who
    // decided and when, a schedule, a withdrawal.
    let (mut status, parked_at, decided_at, decided_by, sent_at, message_id) = approval_status(state, &history);
    if fate.contains("WITHDRAWN") {
        status = "withdrawn".into(); // also when the ledger has no row for it
    }
    Json(json!({
        "ok": true,
        "approval_id": id,
        "state": state,
        "status": status,
        "fate": fate,
        "parked_at": parked_at,
        "decided_at": decided_at,
        "decided_by": decided_by,
        "sent_at": sent_at,
        "message_id": message_id,
        "history": history,
        // The one an unattended caller needs, and the reason this route exists:
        // expiring is not the same as never having been asked for.
        "retry_is_safe": state == "expired" || state == "rejected",
    }))
    .into_response()
}

// ---- GET /api/email/log ---------------------------------------------------

/// The send-audit ledger (AMUX-1897): one call answers "who sent X and
/// when". `session=unattributed` returns records sent without the header.
pub async fn send_log(
    Extension(ctx): Extension<Arc<EmailCtx>>,
    Query(qs): Query<HashMap<String, String>>,
) -> Response {
    let days: i64 = qs.get("days").and_then(|v| v.parse().ok()).unwrap_or(7);
    let limit: usize = qs
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(50)
        .min(500);
    let session = qs
        .get("session")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    Json(read_email_log(ctx.client.home(), days, limit, &session)).into_response()
}

// ---------------------------------------------------------------------------
// Tests — mocked transport + temp homes only. No network, no live token
// files, no credential values.
// ---------------------------------------------------------------------------

/// Pick an envelope field for the send-audit row: the value the send actually
/// RESOLVED, else the frozen payload's, else null.
///
/// AMUX-4974. The approve path logged `to` and `subject` straight from the
/// frozen approval payload. That is correct for `send`, whose payload carries
/// both, and empty for `reply`, whose payload deliberately does not: a reply's
/// recipient and subject are resolved by `reply_send` from the anchor message
/// at send time. This is the same gap GT-58 closed for the DIRECT reply path,
/// reappearing on the approved one, which is why that fix measured clean while
/// the ledger still had holes.
///
/// Measured on the live ledger before this: 5 of 16 `endpoint=reply` rows had
/// `to: ""` and `subject: ""`, newest 2026-09-18, against 0 of 147 sends. Every
/// one of the five was an APPROVED reply, so the rows missing a recipient were
/// exactly the ones a human had been asked to authorise.
///
/// Returns null rather than "" when neither source has it, because an empty
/// string is a legitimate value for a header and reads as "we recorded no
/// recipient" rather than "there was none".
pub(crate) fn resolved_envelope(res: &Value, key: &str, from_payload: &str) -> Value {
    if let Some(v) = res.get(key) {
        let usable = match v {
            Value::Null => false,
            Value::String(s) => !s.trim().is_empty(),
            _ => true,
        };
        if usable {
            return v.clone();
        }
    }
    if from_payload.trim().is_empty() {
        Value::Null
    } else {
        Value::String(from_payload.to_string())
    }
}

#[cfg(test)]
mod tests {
    // ---- AMUX-3103: the connector-scope eval -----------------------------
    //
    // The owner's acceptance for the whole connectors block is "verify/validate
    // access in UNHAPPY paths", so these are written as the acceptance test and
    // not as an afterthought. Each one is a path that must DENY, plus the happy
    // path beside it — a deny-everything bug and a deny-nothing bug look
    // identical if you only test one side.
    fn scope_home(layers: &[(&str, &str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("env")).unwrap();
        std::fs::create_dir_all(dir.path().join("sessions")).unwrap();
        for (level, name, body) in layers {
            let p = match *level {
                "global" => dir.path().join("amux.env"),
                "group" => dir.path().join("env").join(format!("{name}.env")),
                _ => dir.path().join("sessions").join(format!("{name}.env")),
            };
            std::fs::write(p, body).unwrap();
        }
        dir
    }

    #[test]
    fn unscoped_lane_is_unrestricted_so_nothing_breaks_on_rollout() {
        let d = scope_home(&[("worker", "w", "CC_TAGS=gtm\n")]);
        // No AMUX_GMAIL_ACCOUNTS anywhere: the caller's `from` stands untouched.
        assert!(matches!(
            gmail_scope_check(d.path(), "w", "anyone@example.com"),
            Ok(None)
        ));
    }

    #[test]
    fn wrong_account_is_denied_and_told_what_it_may_use() {
        let d = scope_home(&[("worker", "w", "AMUX_GMAIL_ACCOUNTS=personal@gmail.com\n")]);
        let denial = gmail_scope_check(d.path(), "w", "owner@mixpeek.com")
            .expect_err("a lane scoped to personal MUST NOT send as owner@mixpeek.com");
        assert_eq!(denial["blocked"], "connector_scope");
        assert_eq!(denial["requested"], "owner@mixpeek.com");
        // The refusal must be actionable: naming the allowed set is what stops
        // the caller retrying the same thing (the AMUX-2325 lesson).
        assert!(denial["error"]
            .as_str()
            .unwrap()
            .contains("personal@gmail.com"));
        assert!(denial["how_to_change"]
            .as_str()
            .unwrap()
            .contains("AMUX_GMAIL_ACCOUNTS"));
    }

    #[test]
    fn right_account_is_allowed_case_insensitively() {
        let d = scope_home(&[(
            "worker",
            "w",
            "AMUX_GMAIL_ACCOUNTS=info@mixpeek.com,owner@mixpeek.com\n",
        )]);
        assert!(matches!(
            gmail_scope_check(d.path(), "w", "owner@mixpeek.com"),
            Ok(None)
        ));
        // Addresses are case-insensitive; a scope that rejected Owner@ would be a
        // deny-the-right-account bug, which is the failure users report as broken.
        assert!(matches!(
            gmail_scope_check(d.path(), "w", "Owner@Mixpeek.com"),
            Ok(None)
        ));
    }

    #[test]
    fn omitted_from_defaults_into_scope_not_to_the_global_default() {
        // The subtle one. Without this, a lane scoped to the personal account
        // still sends as owner@mixpeek.com whenever `from` is omitted, because
        // the handler's historical default fires — scoped in name only.
        let d = scope_home(&[("worker", "w", "AMUX_GMAIL_ACCOUNTS=personal@gmail.com\n")]);
        match gmail_scope_check(d.path(), "w", "") {
            Ok(Some(defaulted)) => assert_eq!(defaulted, "personal@gmail.com"),
            other => panic!("expected the scoped default, got {other:?}"),
        }
    }

    #[test]
    fn worker_scope_overrides_group_scope() {
        // The owner's actual layout: the mixpeek GROUP gets the work accounts, one
        // worker is moved to the personal account. This is the end-to-end proof
        // that connector scope rides the global->group->worker layers rather
        // than being a second mechanism.
        let d = scope_home(&[
            ("global", "", "AMUX_GMAIL_ACCOUNTS=info@mixpeek.com\n"),
            (
                "group",
                "mixpeek",
                "AMUX_GMAIL_ACCOUNTS=info@mixpeek.com,owner@mixpeek.com\n",
            ),
            (
                "worker",
                "refresh-house",
                "CC_TAGS=mixpeek\nAMUX_GMAIL_ACCOUNTS=personal@gmail.com\n",
            ),
            ("worker", "backend", "CC_TAGS=mixpeek\n"),
        ]);
        // worker layer wins for the overridden lane
        assert!(gmail_scope_check(d.path(), "refresh-house", "owner@mixpeek.com").is_err());
        assert!(matches!(
            gmail_scope_check(d.path(), "refresh-house", "personal@gmail.com"),
            Ok(None)
        ));
        // a lane with no worker override inherits the GROUP layer, not global
        assert!(matches!(
            gmail_scope_check(d.path(), "backend", "owner@mixpeek.com"),
            Ok(None)
        ));
        assert!(gmail_scope_check(d.path(), "backend", "personal@gmail.com").is_err());
    }

    use super::*;
    use crate::db::Store;
    use crate::integrations::email::HttpTransport;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use std::sync::Mutex;
    use tower::ServiceExt;

    /// Scripted transport (same shape as the integrations::email mock):
    /// first (method, url-substring) match wins and pops.
    struct MockHttp {
        calls: Mutex<Vec<(String, String, Option<Value>)>>,
        script: Mutex<Vec<(String, String, u16, Value)>>,
    }
    impl MockHttp {
        fn new(script: Vec<(&str, &str, u16, Value)>) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                script: Mutex::new(
                    script
                        .into_iter()
                        .map(|(m, u, s, v)| (m.to_string(), u.to_string(), s, v))
                        .collect(),
                ),
            })
        }
        fn answer(
            &self,
            method: &str,
            url: &str,
            body: Option<&Value>,
        ) -> Result<(u16, Value), String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.into(), url.into(), body.cloned()));
            let mut script = self.script.lock().unwrap();
            if let Some(pos) = script
                .iter()
                .position(|(m, sub, _, _)| m == method && url.contains(sub.as_str()))
            {
                let (_, _, status, v) = script.remove(pos);
                return Ok((status, v));
            }
            Err(format!("mock has no answer for {method} {url}"))
        }
    }
    #[async_trait]
    impl HttpTransport for MockHttp {
        async fn get(&self, url: &str, _b: Option<&str>) -> Result<(u16, Value), String> {
            self.answer("GET", url, None)
        }
        async fn post_json(
            &self,
            url: &str,
            _b: Option<&str>,
            body: &Value,
        ) -> Result<(u16, Value), String> {
            self.answer("POST", url, Some(body))
        }
        async fn post_form(
            &self,
            url: &str,
            form: &[(String, String)],
        ) -> Result<(u16, Value), String> {
            let v = Value::Object(
                form.iter()
                    .map(|(k, val)| (k.clone(), json!(val)))
                    .collect(),
            );
            self.answer("FORM", url, Some(&v))
        }
        async fn post_raw(
            &self,
            url: &str,
            _b: Option<&str>,
            _ct: &str,
            body: String,
        ) -> Result<(u16, String), String> {
            let (st, v) = self.answer("RAW", url, Some(&Value::String(body)))?;
            Ok((
                st,
                v.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string()),
            ))
        }
    }

    const ACCT: &str = "acct@example.com";

    /// A worker's outside email with no `from` (sandbox, 2026-11-12: the contoso
    /// worker's draft, approved seven times, failed every release with "invalid
    /// connector account or family"). With one connected account it is held
    /// FROM that account and goes out when an admin approves it; with two, it is
    /// refused before anything is held, since no release could ever send it.
    #[tokio::test]
    async fn a_send_without_from_is_held_from_the_only_account_or_refused_before_the_hold() {
        const ADMIN: [(&str, &str); 4] = [
            ("x-amux-local-member-verified", "1"),
            ("x-amux-local-member-actor", "member:owner@x.com"),
            ("x-amux-session", "member:owner@x.com"),
            ("x-amux-local-member-admin", "1"),
        ];
        let draft = json!({ "to": "cto@customer.com", "subject": "Q", "body": "draft",
                            "force_new_thread": true });
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            ("POST", "/messages/send", 200, json!({ "id": "x", "threadId": "t" })),
        ]);
        let (app, _d, _r) = app_with(http, home.path());
        let (st, held) =
            send_req(&app, "POST", "/api/email/send", Some(draft.clone()), &[("x-amux-session", "contoso")]).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "held for approval: {held}");
        let id = held["approval_id"].as_str().expect("held, with an id").to_string();
        let (st, ok) =
            send_req(&app, "POST", &format!("/api/email/approve/{id}"), None, &ADMIN).await;
        assert_eq!(st, StatusCode::OK, "the release sends from the only account: {ok}");
        let log = crate::integrations::email::read_email_log(home.path(), 1, 50, "");
        let row = log["log"].as_array().cloned().unwrap_or_default().into_iter()
            .find(|x| x.get("approved") == Some(&json!(true)))
            .expect("the release is in the ledger");
        assert_eq!(row["from"], json!(ACCT));

        // Two accounts and no `from`: refused now, and nothing waits for a human.
        let home = temp_home();
        std::fs::copy(
            home.path().join(format!("gmail-tokens/{ACCT}.json")),
            home.path().join("gmail-tokens/other@example.com.json"),
        )
        .unwrap();
        let http = MockHttp::new(vec![]);
        let (app, _d, _r) = app_with(http, home.path());
        let (st, e) =
            send_req(&app, "POST", "/api/email/send", Some(draft), &[("x-amux-session", "contoso")]).await;
        assert_ne!(st, StatusCode::OK, "{e}");
        assert!(e.get("approval_id").is_none(), "no dead draft is held: {e}");
        let (_, pending) = send_req(&app, "GET", "/api/email/approvals", None, &[]).await;
        assert_eq!(pending["pending"], json!([]), "{pending}");
    }

    /// A file mailbox is draft-only: a worker's send from it is held for the
    /// owner, the release is refused by name and sends nothing, and the draft
    /// stays waiting (intent-first: "a draft = the email API, held for OK").
    /// In-memory app with no Gmail mocked: any real send would fail the test.
    #[tokio::test]
    async fn a_file_mailbox_holds_a_draft_and_never_sends_it() {
        const ADMIN: [(&str, &str); 4] = [
            ("x-amux-local-member-verified", "1"),
            ("x-amux-local-member-actor", "member:owner@x.com"),
            ("x-amux-session", "member:owner@x.com"),
            ("x-amux-local-member-admin", "1"),
        ];
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("mailboxes")).unwrap();
        std::fs::write(home.path().join("mailboxes/household.json"),
            json!({"account": "dana@household.test", "messages": []}).to_string()).unwrap();
        let http = MockHttp::new(vec![]);
        let (app, _d, _r) = app_with(http, home.path());
        let draft = json!({"to": "marcy@campkaylie.test", "subject": "Rafi's waitlist", "body": "Hi Marcy", "conv": "o:ocamp1"});
        let (st, held) = send_req(&app, "POST", "/api/email/send", Some(draft.clone()), &[("x-amux-session", "family")]).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "held for the owner: {held}");
        let id = held["approval_id"].as_str().expect("held, with an id").to_string();
        assert_eq!(held["preview"]["from"], "dana@household.test", "from the only mailbox: {held}");
        assert_eq!(held["preview"]["conv"], "o:ocamp1", "the conversation it was written in: {held}");
        let (st, e) = send_req(&app, "POST", &format!("/api/email/approve/{id}"), None, &ADMIN).await;
        assert_eq!(st, StatusCode::CONFLICT, "{e}");
        assert_eq!(e["code"], "draft_only_mailbox");
        let (_, pending) = send_req(&app, "GET", "/api/email/approvals", None, &[]).await;
        assert!(pending["pending"].to_string().contains(&id), "still waiting: {pending}");
        // The owner sending from it directly is refused too.
        let (st, e) = send_req(&app, "POST", "/api/email/send", Some(draft), &[]).await;
        assert_ne!(st, StatusCode::OK, "{e}");
        let log = crate::integrations::email::read_email_log(home.path(), 1, 50, "");
        assert!(!log["log"].as_array().unwrap().iter().any(|x| x.get("approved") == Some(&json!(true))),
            "nothing was released: {log}");
    }

    /// Temp amux home with one connected account (PLACEHOLDER token values
    /// only — never real credentials).
    fn temp_home() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path().join("gmail-tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        std::fs::write(
            tokens.join(format!("{ACCT}.json")),
            json!({
                "token": "PLACEHOLDER_ACCESS",
                "refresh_token": "PLACEHOLDER_REFRESH",
                "token_uri": "https://oauth2.googleapis.com/token",
                "client_id": "PLACEHOLDER_ID",
                "client_secret": "PLACEHOLDER_SECRET",
            })
            .to_string(),
        )
        .unwrap();
        dir
    }

    fn app_with(
        http: Arc<MockHttp>,
        home: &std::path::Path,
    ) -> (axum::Router, tempfile::TempDir, Arc<IntegrationRegistry>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("email-api-test.db")).unwrap());
        let state = AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let registry = Arc::new(IntegrationRegistry::new());
        let ctx = Arc::new(EmailCtx {
            crm_store: Some(store),
            client: Arc::new(GmailClient::new(http, home.to_path_buf())),
            registry: registry.clone(),
        });
        let router = Router::new()
            .nest("/api/email", routes_with(ctx))
            .with_state(state);
        (router, dir, registry)
    }

    /// NetSuite worker, 2026-10-26: "no way to fetch an email attachment (the
    /// endpoint returns 404)". A wrong path now names the real ones, the ids
    /// can travel in the query, and the catch-all does not swallow a real route.
    #[tokio::test]
    async fn a_wrong_email_path_names_the_attachment_routes() {
        let home = tempfile::tempdir().unwrap();
        let (app, _d, _r) = app_with(MockHttp::new(vec![]), home.path());
        let (st, v) = send_req(&app, "GET", "/api/email/attachments/abc", None, &[]).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert!(v["routes"].as_array().unwrap().iter().any(|r| r.as_str().unwrap().contains("/attachments/{attachment_id}")), "{v}");
        let (st, v) = send_req(&app, "GET", "/api/email/attachment?message_id=x", None, &[]).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
        assert!(v["error"].as_str().unwrap().contains("attachment_id"));
        // A real route still answers as itself, not as the catch-all.
        let (_st, v) = send_req(&app, "GET", "/api/email/approval/apr_0000000000000000", None, &[]).await;
        assert!(v.get("routes").is_none(), "{v}");
    }

    /// AF-540. gtm-engine measured every approval ever created: 60 total, and
    /// ALL THREE real expirations are the unattended caller — one scheduled tick's
    /// welcome email at 04:07 and 12:07 against a 1h TTL. That caller wakes to
    /// find its draft gone and needs to tell "expired" from "never existed",
    /// which are the two states a 404 used to blur.
    ///
    /// Every arm, because the point of the route is the DISTINCTION, and a route
    /// tested on one state cannot make one.
    #[tokio::test]
    async fn the_fate_of_an_approval_is_readable_without_attempting_to_approve_it() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(crate::api::email_approval::approvals_dir(home.path())).unwrap();
        let (app, _d, _r) = app_with(MockHttp::new(vec![]), home.path());

        // 1. an id nothing has ever heard of
        let (st, v) = send_req(
            &app,
            "GET",
            "/api/email/approval/apr_0000000000000000",
            None,
            &[],
        )
        .await;
        assert_eq!(
            st,
            StatusCode::OK,
            "a read must not 404: the answer IS the payload"
        );
        assert_eq!(v["state"], json!("unknown"));
        assert_eq!(
            v["retry_is_safe"],
            json!(false),
            "we cannot say a retry is safe for an id we never saw"
        );

        // 2. pending — the one state the caller can still act on, and the one
        //    fate() alone answers non-committally because no terminal file exists.
        let id = crate::api::email_approval::create_approval(
            home.path(),
            "gtm-ticker",
            "send",
            json!({"to": "x@example.invalid"}),
            json!({"subject": "s"}),
        )
        .unwrap();
        let (_, v) = send_req(&app, "GET", &format!("/api/email/approval/{id}"), None, &[]).await;
        assert_eq!(v["state"], json!("pending"), "{v}");
        assert_eq!(
            v["expires_in_s"],
            Value::Null,
            "AMUX-5240: an email approval has no deadline, so it must not show one: {v}"
        );
        assert_eq!(
            v["retry_is_safe"],
            json!(false),
            "re-asking while one is still pending would duplicate it"
        );

        // 3. rejected
        let rid = crate::api::email_approval::create_approval(
            home.path(),
            "gtm-ticker",
            "send",
            json!({}),
            json!({}),
        )
        .unwrap();
        crate::api::email_approval::discard(home.path(), &rid, "dashboard");
        let (_, v) = send_req(
            &app,
            "GET",
            &format!("/api/email/approval/{rid}"),
            None,
            &[],
        )
        .await;
        assert_eq!(v["state"], json!("rejected"), "{v}");
        assert_eq!(v["retry_is_safe"], json!(true));

        // 4. EXPIRED. Email approvals stopped expiring in AMUX-5240, so an
        //    aged send stays pending; the `.expired.json` files already in the
        //    store (every pre-5240 expiration) must still read as expired.
        let eid = crate::api::email_approval::create_approval(
            home.path(),
            "gtm-ticker",
            "send",
            json!({}),
            json!({}),
        )
        .unwrap();
        let dir = crate::api::email_approval::approvals_dir(home.path());
        let f = dir.join(format!("{eid}.json"));
        let mut doc: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        doc["created"] = json!(
            doc["created"].as_f64().unwrap() - crate::api::email_approval::APPROVAL_TTL_S - 5.0
        );
        std::fs::write(&f, doc.to_string()).unwrap();
        let _ = crate::api::email_approval::list_pending(home.path());
        let (_, still) =
            send_req(&app, "GET", &format!("/api/email/approval/{eid}"), None, &[]).await;
        assert_eq!(still["state"], json!("pending"), "aged email draft stays pending: {still}");
        // The pre-fix specimen: a file the old TTL sweep renamed.
        std::fs::rename(&f, dir.join(format!("{eid}.expired.json"))).unwrap();
        let (_, v) = send_req(
            &app,
            "GET",
            &format!("/api/email/approval/{eid}"),
            None,
            &[],
        )
        .await;
        assert_eq!(v["state"], json!("expired"), "{v}");
        assert!(v["fate"].as_str().unwrap().contains("EXPIRED"), "{v}");
        assert_eq!(
            v["retry_is_safe"],
            json!(true),
            "the whole point: the caller may ask again"
        );

        // 5. THE CONTROL. expired and unknown must not collapse into each other —
        //    that blur is the defect, and a test that only checked `ok` would pass
        //    with both answering the same string.
        let (_, unk) = send_req(
            &app,
            "GET",
            "/api/email/approval/apr_1111111111111111",
            None,
            &[],
        )
        .await;
        assert_ne!(
            unk["state"], v["state"],
            "expired and never-existed must stay distinguishable"
        );
        assert_ne!(unk["fate"], v["fate"]);
    }

    /// AF-1812 (gtm-campaigns, apr_f02d21fd310227bc): GET /approvals/<id>, the
    /// plural every other approval route uses, was a 404 whose fields a worker
    /// read as null; it then told the owner a delivered send was still waiting
    /// on him. Both spellings now say sent, when, and who approved it.
    #[tokio::test]
    async fn an_approved_and_delivered_send_reads_as_sent_with_its_times() {
        let home = tempfile::tempdir().unwrap();
        let (app, _d, _r) = app_with(MockHttp::new(vec![]), home.path());
        let id = crate::api::email_approval::create_approval(home.path(), "gtm-campaigns", "send",
            json!({"to": "joel@example.invalid"}), json!({"subject": "following up"})).unwrap();
        crate::integrations::email::email_log(home.path(), json!({"endpoint": "send", "blocked": "approval_required",
            "approval_id": id, "session": "gtm-campaigns", "to": "joel@example.invalid", "ts": "2026-12-11T15:00:00.000000Z"}));
        for path in [format!("/api/email/approvals/{id}"), format!("/api/email/approval/{id}")] {
            let (st, v) = send_req(&app, "GET", &path, None, &[]).await;
            assert_eq!(st, StatusCode::OK, "{path}: {v}");
            assert_eq!((v["state"].as_str(), v["status"].as_str()), (Some("pending"), Some("pending")), "{v}");
            assert_eq!(v["parked_at"], json!("2026-12-11T15:00:00.000000Z"));
        }
        // Released and delivered, as approve writes it.
        let dir = crate::api::email_approval::approvals_dir(home.path());
        std::fs::rename(dir.join(format!("{id}.json")), dir.join(format!("{id}.approved.json"))).unwrap();
        crate::integrations::email::email_log(home.path(), json!({"endpoint": "send", "via": "gmail", "approved": true,
            "approval_id": id, "approved_by": "dashboard", "approver_verified": true, "session": "gtm-campaigns",
            "to": "joel@example.invalid", "id": "gm_sent_1", "body_preview": "secret words", "ts": "2026-12-11T15:43:00.000000Z"}));
        let (st, v) = send_req(&app, "GET", &format!("/api/email/approvals/{id}"), None, &[]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["state"], json!("released"), "the file's state is unchanged for its callers: {v}");
        assert_eq!(v["status"], json!("sent"), "{v}");
        assert_eq!(v["sent_at"], json!("2026-12-11T15:43:00.000000Z"));
        assert_eq!(v["decided_at"], json!("2026-12-11T15:43:00.000000Z"));
        assert_eq!(v["decided_by"], json!("dashboard"));
        assert_eq!(v["message_id"], json!("gm_sent_1"));
        assert_eq!(v["history"].as_array().unwrap().len(), 2);
        assert!(!v.to_string().contains("secret words"), "the history never carries the body: {v}");
        // Released with no delivery row yet is approved, not sent.
        let id2 = crate::api::email_approval::create_approval(home.path(), "gtm-campaigns", "send", json!({}), json!({})).unwrap();
        std::fs::rename(dir.join(format!("{id2}.json")), dir.join(format!("{id2}.approved.json"))).unwrap();
        let (_, v) = send_req(&app, "GET", &format!("/api/email/approvals/{id2}"), None, &[]).await;
        assert_eq!((v["status"].as_str(), v["sent_at"].clone()), (Some("approved"), Value::Null), "{v}");
    }

    async fn send_req(
        app: &axum::Router,
        method: &str,
        path: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        let mut b = Request::builder().method(method).uri(path);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let req = match body {
            Some(v) => b
                .header("content-type", "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        };
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, v)
    }

    /// AF-704: a page_token is a single Gmail account's opaque cursor, and
    /// the unified inbox merges + re-sorts several accounts per call, so
    /// there is no combined cursor a resumed fan-out could mean. Refused
    /// rather than silently ignored, which would have looked like paging
    /// worked while quietly re-running the same unified page every time.
    #[tokio::test]
    async fn page_token_without_account_is_refused_not_silently_ignored() {
        let home = tempfile::tempdir().unwrap();
        let (app, _d, _r) = app_with(MockHttp::new(vec![]), home.path());
        let (st, v) = send_req(&app, "GET", "/api/email/inbox?page_token=abc", None, &[]).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!(v["error"], json!("page_token requires account"));
    }

    /// AMUX-3809: a dead credential is a REFUSAL (403), a real upstream fault is
    /// still a FAULT (502), and the classifier must not confuse them.
    ///
    /// The last two cells are the controls and they are the reason this parses
    /// JSON instead of searching for "invalid_grant". A 502 whose body merely
    /// MENTIONS a refusal code is still amux failing, and a substring match
    /// would hand it a 403 and stop the 5xx detector ever seeing it again.
    #[test]
    fn a_revoked_token_is_403_but_a_real_fault_stays_502() {
        let revoked = r#"token refresh failed (400): {"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#;
        assert_eq!(
            oauth_refusal_code(revoked).as_deref(),
            Some("invalid_grant")
        );
        assert_eq!(email_err(revoked).status(), StatusCode::FORBIDDEN);

        // CONTROL 1: an upstream 5xx with no OAuth code is a genuine fault.
        let boom = "gmail API returned 503: backend unavailable";
        assert_eq!(oauth_refusal_code(boom), None);
        assert_eq!(email_err(boom).status(), StatusCode::BAD_GATEWAY);

        // CONTROL 2: a fault whose body MENTIONS a refusal code, without it
        // being the error, must stay 502. Substring matching fails this.
        let mentions =
            r#"gmail API returned 500: {"error":"internal","detail":"not invalid_grant"}"#;
        assert_eq!(oauth_refusal_code(mentions).as_deref(), Some("internal"));
        assert_eq!(email_err(mentions).status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn send_validations_match_python() {
        let home = temp_home();
        let (app, _d, _r) = app_with(MockHttp::new(vec![]), home.path());
        // Threading headers rejected with Python's message.
        let (st, e) = send_req(
            &app,
            "POST",
            "/api/email/send",
            Some(json!({ "to": "x@y.co", "subject": "s", "body": "b", "in_reply_to": "<m@x>" })),
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(e["error"]
            .as_str()
            .unwrap()
            .contains("'in_reply_to' is not supported"));
        // Required fields.
        let (st, e) = send_req(
            &app,
            "POST",
            "/api/email/send",
            Some(json!({ "to": "x@y.co" })),
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(e["error"], json!("to, subject, and body are required"));
        // Address validation, comma lists validated per part.
        let (st, e) = send_req(
            &app,
            "POST",
            "/api/email/send",
            Some(json!({ "to": "good@x.co, not-an-addr", "subject": "s", "body": "b" })),
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(e["error"], json!("invalid email address: not-an-addr"));
    }

    #[tokio::test]
    async fn send_from_unconnected_account_is_honest_501() {
        let home = temp_home();
        let (app, _d, _r) = app_with(MockHttp::new(vec![]), home.path());
        let (st, e) = send_req(
            &app,
            "POST",
            "/api/email/send",
            // Internal recipient: the AMUX-3510 gate must not preempt the
            // 501 this test pins (external+worker is gated first by design).
            Some(
                json!({ "to": "ops@mixpeek.com", "subject": "s", "body": "b",
                         "from": "other@nowhere.com", "force_new_thread": true }),
            ),
            &[("x-amux-session", "gtm-lane")],
        )
        .await;
        assert_eq!(st, StatusCode::NOT_IMPLEMENTED);
        assert!(e["error"].as_str().unwrap().contains("not ported"), "{e}");

        // GE-621: the refusal must be VISIBLE in the audited log — an off-account
        // send attempt that leaves no trace is the incident's invisibility. The
        // refusal now writes a `via:"refused"` entry a sweep of /api/email/log can
        // find, so "someone keeps trying to send from a non-connected account"
        // self-announces (two-fixes rule).
        let log = crate::integrations::email::read_email_log(home.path(), 1, 50, "");
        let entries = log["log"].as_array().cloned().unwrap_or_default();
        let refused = entries
            .iter()
            .find(|x| x.get("refused") == Some(&json!(true)))
            .expect("the refused send must be recorded in the audited email log");
        assert_eq!(refused["from"], json!("other@nowhere.com"));
        assert_eq!(refused["endpoint"], json!("send"));
        assert_eq!(refused["via"], json!("refused"));
        assert_eq!(refused["session"], json!("gtm-lane"));
        // A refusal must never be recorded as a successful gmail send.
        assert!(
            entries
                .iter()
                .all(|x| x.get("via") != Some(&json!("gmail"))),
            "a refused send must not appear as via:gmail"
        );
    }

    #[tokio::test]
    async fn send_happy_path_writes_attributed_audit_and_updates_registry() {
        let home = temp_home();
        let http = MockHttp::new(vec![
            // Guard probe finds no active thread.
            ("GET", "/messages?q=", 200, json!({ "messages": [] })),
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "m1", "threadId": "t1" }),
            ),
        ]);
        let (app, _d, reg) = app_with(http, home.path());
        let (st, res) = send_req(
            &app,
            "POST",
            "/api/email/send",
            // ops@mixpeek.com: INTERNAL, so this stays a plain attributed
            // send — worker sends to external recipients are the approval
            // gate's own cells now (AMUX-3510).
            Some(
                json!({ "to": "ops@mixpeek.com", "subject": "Hi", "body": "hello",
                         "from": ACCT, "cc": "" }),
            ),
            &[("x-amux-session", "tester-session")],
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{res}");
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["via"], json!("gmail"));
        assert_eq!(res["from"], json!(ACCT));
        assert_eq!(res["cc"], Value::Null); // Python: cc or None
        assert_eq!(res["id"], json!("m1"));
        assert_eq!(res["thread_id"], json!("t1"));
        // The send-audit ledger recorded the attributed send (AMUX-1897)...
        let (st, log) = send_req(&app, "GET", "/api/email/log?days=1", None, &[]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(log["count"], json!(1));
        assert_eq!(log["log"][0]["session"], json!("tester-session"));
        assert_eq!(log["log"][0]["endpoint"], json!("send"));
        assert_eq!(log["log"][0]["to"], json!("ops@mixpeek.com"));
        // ...and the filter works both ways.
        let (_, none) = send_req(
            &app,
            "GET",
            "/api/email/log?session=unattributed",
            None,
            &[],
        )
        .await;
        assert_eq!(none["count"], json!(0));
        // A real successful call is what proves email available (RR-0073).
        assert_eq!(reg.get("email"), Some(IntegrationState::Available));
    }

    #[tokio::test]
    async fn new_thread_guard_blocks_with_candidate_and_force_bypasses() {
        let ui = crate::api::session_verbs::ui_token_of(None);
        let home = temp_home();
        let meta = json!({
            "id": "g9", "threadId": "T7",
            "payload": { "headers": [
                { "name": "From", "value": "ceo@customer.com" },
                { "name": "Subject", "value": "Pilot" },
                { "name": "Message-ID", "value": "<pilot@x>" },
                { "name": "Date", "value": "Sun, 09 Aug 2026 10:00:00 -0400" },
            ]},
        });
        let http = MockHttp::new(vec![
            (
                "GET",
                "/messages?q=",
                200,
                json!({ "messages": [{ "id": "g9" }] }),
            ),
            ("GET", "/messages/g9", 200, meta),
        ]);
        let (app, _d, _r) = app_with(http, home.path());
        let (st, e) = send_req(
            &app,
            "POST",
            "/api/email/send",
            Some(json!({ "to": "ceo@customer.com", "subject": "s", "body": "b", "from": ACCT })),
            &[("x-amux-ui-token", ui.as_str())],
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{e}");
        assert_eq!(e["blocked"], json!(true));
        assert_eq!(e["recipient"], json!("ceo@customer.com"));
        assert_eq!(e["candidate_thread"]["message_id"], json!("<pilot@x>"));
        assert_eq!(
            e["reply_instead"]["endpoint"],
            json!("POST /api/email/reply")
        );
        assert_eq!(e["reply_instead"]["body"]["message_id"], json!("<pilot@x>"));
        assert_eq!(e["or_force"]["force_new_thread"], json!(true));

        // force_new_thread skips the guard and sends.
        let http2 = MockHttp::new(vec![
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "m2", "threadId": "t2" }),
            ),
        ]);
        let (app2, _d2, _r2) = app_with(http2, home.path());
        let (st, res) = send_req(
            &app2,
            "POST",
            "/api/email/send",
            Some(
                json!({ "to": "ceo@customer.com", "subject": "s", "body": "b",
                         "from": ACCT, "force_new_thread": true }),
            ),
            &[("x-amux-ui-token", ui.as_str())],
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{res}");
        assert_eq!(res["id"], json!("m2"));
    }

    #[tokio::test]
    async fn reply_dry_run_and_validation() {
        let home = temp_home();
        let (app, _d, _r) = app_with(MockHttp::new(vec![]), home.path());
        // Missing everything -> Python's message.
        let (st, e) = send_req(&app, "POST", "/api/email/reply", Some(json!({})), &[]).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(
            e["error"],
            json!("message_id (or reply_to_latest_from) and body are required")
        );
        // dry_run answers without sending (no mock entries were consumed).
        let (st, res) = send_req(
            &app,
            "POST",
            "/api/email/reply",
            Some(json!({ "message_id": "<m@x>", "dry_run": true })),
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(res["dry_run"], json!(true));
        assert_eq!(res["would_reply_to"], json!("<m@x>"));
        assert_eq!(
            res["note"],
            json!("no email sent — repeat without dry_run to send")
        );
    }

    #[tokio::test]
    async fn reply_happy_path_reports_threading_proof() {
        let home = temp_home();
        // w1 is EXEMPTED below: derive_reply_plan refuses all-internal
        // threads by construction, so every worker reply is external-facing
        // and would hit the AMUX-3510 gate — the exemption keeps this the
        // plain threading-proof case AND exercises the env knob end to end.
        std::fs::write(
            home.path().join("server.env"),
            "AMUX_EMAIL_EXTERNAL_EXEMPT=w1\n",
        )
        .unwrap();
        let orig = json!({
            "id": "g1", "threadId": "T1",
            "payload": { "headers": [
                { "name": "Message-ID", "value": "<orig@ext>" },
                { "name": "Subject", "value": "Deal" },
                { "name": "From", "value": "p@customer.com" },
                { "name": "To", "value": ACCT },
            ]},
        });
        let http = MockHttp::new(vec![
            (
                "GET",
                "q=rfc822msgid",
                200,
                json!({ "messages": [{ "id": "g1" }] }),
            ),
            ("GET", "/messages/g1", 200, orig),
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "m3", "threadId": "T1" }),
            ),
        ]);
        let (app, _d, _reg) = app_with(http, home.path());
        let (st, res) = send_req(
            &app,
            "POST",
            "/api/email/reply",
            Some(json!({ "message_id": "<orig@ext>", "body": "thanks", "from": ACCT })),
            &[("x-amux-worker", "w1")],
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{res}");
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["message_id"], json!("<orig@ext>"));
        assert_eq!(res["via"], json!("gmail"));
        assert_eq!(res["threaded"], json!(true));
        assert_eq!(res["orig_thread_id"], json!("T1"));
        // Audit line for the reply, attributed via X-Amux-Worker.
        let (_, log) = send_req(&app, "GET", "/api/email/log", None, &[]).await;
        assert_eq!(log["log"][0]["endpoint"], json!("reply"));
        assert_eq!(log["log"][0]["session"], json!("w1"));
        assert_eq!(log["log"][0]["in_reply_to"], json!("<orig@ext>"));
        // GT-58: reply rows logged to/subject as NULL while send rows carried
        // both, so AMUX-1897 forensics could not attribute any reply to a
        // recipient and ledger consumers got structural false-negatives
        // (gtm's corrective sender fell back to Sent-mailbox search). The
        // resolved envelope must land in the ledger row and the response.
        assert_eq!(log["log"][0]["to"], json!("p@customer.com"));
        assert_eq!(log["log"][0]["subject"], json!("Re: Deal"));
        assert_eq!(res["to"], json!("p@customer.com"));
        assert_eq!(res["subject"], json!("Re: Deal"));
    }

    #[tokio::test]
    async fn search_requires_q_and_inbox_envelope_shape() {
        let home = temp_home();
        let meta = json!({
            "id": "g1", "threadId": "T", "snippet": "snip", "labelIds": ["INBOX"],
            "payload": { "headers": [
                { "name": "From", "value": "a@ext.com" },
                { "name": "To", "value": ACCT },
                { "name": "Subject", "value": "s" },
                { "name": "Date", "value": "Sun, 09 Aug 2026 10:00:00 -0400" },
                { "name": "Message-ID", "value": "<m1@x>" },
            ]},
        });
        let http = MockHttp::new(vec![
            (
                "GET",
                "/messages?q=",
                200,
                json!({ "messages": [{ "id": "g1" }] }),
            ),
            ("GET", "/messages/g1", 200, meta),
        ]);
        let (app, _d, _r) = app_with(http, home.path());
        let (st, e) = send_req(&app, "GET", "/api/email/search", None, &[]).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(e["error"], json!("q parameter is required"));

        let (st, res) = send_req(
            &app,
            "GET",
            &format!("/api/email/inbox?account={ACCT}&count=5&days=3&envelope=1"),
            None,
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{res}");
        assert_eq!(res["returned"], json!(1));
        assert_eq!(res["truncated"], json!(false));
        assert_eq!(res["window_days"], json!(3.0));
        assert_eq!(res["messages"][0]["message_id"], json!("<m1@x>"));
        assert_eq!(res["messages"][0]["account"], json!(ACCT));
    }

    #[tokio::test]
    async fn auth_failure_marks_email_unavailable_in_registry() {
        let ui = crate::api::session_verbs::ui_token_of(None);
        let home = temp_home();
        let http = MockHttp::new(vec![
            // Guard probe fails open (no answer -> latest_matching None).
            ("GET", "/messages?q=", 500, json!({ "error": "x" })),
            // Signature fetch fails silently, send hits a revoked token.
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            ("POST", "/messages/send", 401, json!({ "error": "auth" })),
            (
                "FORM",
                "oauth2.googleapis.com/token",
                400,
                json!({ "error": "invalid_grant", "error_description": "revoked" }),
            ),
        ]);
        let (app, _d, reg) = app_with(http, home.path());
        let (st, e) = send_req(
            &app,
            "POST",
            "/api/email/send",
            Some(json!({ "to": "x@customer.com", "subject": "s", "body": "b", "from": ACCT })),
            &[("x-amux-ui-token", ui.as_str())],
        )
        .await;
        // 403, not 502 (AMUX-3809). This test is named for the REGISTRY half —
        // that an auth failure marks email Unavailable — and its status
        // assertion was incidental. A revoked refresh token is amux DECLINING:
        // nothing here is broken, the account needs re-consent. Asserting 502
        // encoded the defect the 5xx detector then filed a card about.
        assert_eq!(st, StatusCode::FORBIDDEN, "{e}");
        assert_eq!(
            e["needs_auth"],
            json!(true),
            "and it must say what is needed: {e}"
        );
        match reg.get("email") {
            Some(IntegrationState::Unavailable { reason }) => {
                assert!(reason.contains("invalid_grant"), "{reason}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    // ---- AMUX-3510: the external-send approval gate ------------------------
    //
    // The owner's acceptance, in his words: "workers can never send emails to
    // people without explicit permissions." Each cell is a path that must
    // HOLD the send, next to the paths that must still flow — a
    // gate-everything bug and a gate-nothing bug look identical if only one
    // side is tested.

    /// The signup-welcome rule (email_welcome.rs), through the real route:
    /// switched on and asked for, one welcome goes out with its rule; the
    /// same person again, a send without the rule, and a worker without the
    /// switch are all held with the usual approval_required.
    #[tokio::test]
    async fn a_signup_welcome_sends_under_the_rule_once_and_everything_else_is_held() {
        if std::env::var(crate::api::email_welcome::ON_KEY).is_ok() {
            return; // the process env would decide; nothing to assert
        }
        let home = temp_home();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join("sessions").join("ops.env"),
            format!("AMUX_EMAIL_WELCOME_AUTO=1\nAMUX_EMAIL_WELCOME_FROM={ACCT}\n")).unwrap();
        let http = MockHttp::new(vec![
            ("GET", "/messages?q=", 200, json!({ "messages": [] })),
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            ("POST", "/messages/send", 200, json!({ "id": "w1", "threadId": "t1" })),
        ]);
        let (app, _d, _r) = app_with(http.clone(), home.path());
        let welcome = |to: &str, rule: bool| {
            let mut b = json!({ "to": to, "subject": "Welcome to Mixpeek", "body": "Glad you signed up.", "from": ACCT });
            if rule { b["rule"] = json!("signup_welcome"); }
            b
        };
        let (st, res) = send_req(&app, "POST", "/api/email/send", Some(welcome("new.user@acme.io", true)), &[("x-amux-session", "ops")]).await;
        assert_eq!(st, StatusCode::OK, "{res}");
        assert_eq!((res["delivered"].clone(), res["rule"].clone()), (json!(true), json!("signup_welcome")), "{res}");
        assert!(res["message_id"].is_string(), "{res}");
        let (st, res) = send_req(&app, "POST", "/api/email/send", Some(welcome("new.user@acme.io", true)), &[("x-amux-session", "ops")]).await;
        // Not sent again: the welcome ledger refuses the rule, and the held
        // path's duplicate guard answers before any new approval is filed.
        assert_ne!(st, StatusCode::OK, "one welcome per person: {res}");
        assert!(matches!(res["code"].as_str(), Some("email_already_sent" | "approval_required")), "{res}");
        let (st, res) = send_req(&app, "POST", "/api/email/send", Some(welcome("other@acme.io", false)), &[("x-amux-session", "ops")]).await;
        assert_eq!((st, res["code"].clone()), (StatusCode::FORBIDDEN, json!("approval_required")), "no rule asked: {res}");
        let (st, res) = send_req(&app, "POST", "/api/email/send", Some(welcome("third@acme.io", true)), &[("x-amux-session", "someone-else")]).await;
        assert_eq!((st, res["code"].clone()), (StatusCode::FORBIDDEN, json!("approval_required")), "switch off for this worker: {res}");
    }

    #[tokio::test]
    async fn a_worker_external_send_is_frozen_not_sent() {
        let home = temp_home();
        let http = MockHttp::new(vec![
            // Deliberately includes a send answer: if the gate leaks, the mock
            // WOULD answer and the test still fails on the status — the mock
            // never masks a leak as a transport error.
            ("GET", "/messages?q=", 200, json!({ "messages": [] })),
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "leak", "threadId": "t" }),
            ),
        ]);
        let (app, _d, _r) = app_with(http.clone(), home.path());
        let (st, res) = send_req(
            &app,
            "POST",
            "/api/email/send",
            Some(
                json!({ "to": "pat.lee@example.com", "subject": "Update",
                         "body": "hello", "from": ACCT }),
            ),
            &[("x-amux-session", "proseware")],
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{res}");
        assert_eq!(res["code"], json!("approval_required"));
        let apr = res["approval_id"].as_str().unwrap().to_string();
        assert!(crate::api::email_approval::valid_id(&apr));
        assert_eq!(
            res["preview"]["external_recipients"][0],
            json!("pat.lee@example.com")
        );
        // NOTHING reached the transport.
        assert!(
            http.calls
                .lock()
                .unwrap()
                .iter()
                .all(|(m, u, _)| !(m == "POST" && u.contains("/send"))),
            "the gate must hold the send, not fire it"
        );
        // The hold is visible where a human looks: the approvals list and the
        // audited email log (a gated send nobody approves must leave a trace).
        let (_, lst) = send_req(&app, "GET", "/api/email/approvals", None, &[]).await;
        assert_eq!(lst["pending"][0]["id"], json!(apr));
        assert_eq!(lst["pending"][0]["session"], json!("proseware"));
        let log = crate::integrations::email::read_email_log(home.path(), 1, 50, "");
        let held = log["log"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x.get("blocked") == Some(&json!("approval_required")))
            .expect("the hold must be a ledger row");
        assert_eq!(held["approval_id"], json!(apr));
        assert_eq!(held["session"], json!("proseware"));
    }

    // Owner 2026-11-24: "make sure links are always checked". A worker's held
    // send that links to a page which does not load is refused before it is
    // parked; one whose links load is parked with the check on its preview.
    #[tokio::test]
    async fn a_held_send_with_a_dead_link_is_refused_and_a_live_one_carries_the_check() {
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/messages?q=", 200, json!({ "messages": [] })),
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
        ]);
        let (app, _d, _r) = app_with(http.clone(), home.path());
        let live = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let a = l.local_addr().unwrap();
            crate::api::email_links::allow_in_test(a);
            tokio::spawn(async move { axum::serve(l, Router::new().fallback(|| async { "ok" })).await.ok() });
            format!("http://{a}/demo")
        };
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let p = l.local_addr().unwrap().port();
            crate::api::email_links::allow_in_test(l.local_addr().unwrap());
            drop(l);
            format!("http://127.0.0.1:{p}/book")
        };
        let (st, res) = send_req(&app, "POST", "/api/email/send",
            Some(json!({ "to": "pat.lee@example.com", "subject": "Update",
                         "body": format!("Book a time: {dead}"), "from": ACCT })),
            &[("x-amux-session", "proseware")]).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        assert_eq!(res["code"], json!("email_dead_links"));
        assert_eq!(res["dead"][0]["url"], json!(dead));
        let (_, lst) = send_req(&app, "GET", "/api/email/approvals", None, &[]).await;
        assert_eq!(lst["pending"].as_array().map(|a| a.len()), Some(0), "nothing parked: {lst}");
        let log = crate::integrations::email::read_email_log(home.path(), 1, 50, "");
        assert!(log["log"].as_array().unwrap().iter().any(|x| x.get("blocked") == Some(&json!("email_dead_links"))),
            "the refusal is a ledger row");

        let (st, res) = send_req(&app, "POST", "/api/email/send",
            Some(json!({ "to": "pat.lee@example.com", "subject": "Update",
                         "body": format!("Book a time: {live}."), "from": ACCT })),
            &[("x-amux-session", "proseware")]).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{res}");
        assert_eq!(res["code"], json!("approval_required"));
        assert_eq!(res["preview"]["links"]["summary"], json!("1 checked, all live"));
    }

    // Owner 2026-11-24: "everything should use my founder voice and be run
    // thru anti slop skill". A worker's held email that breaks the owner's
    // voice is refused with what broke; with a reason it parks flagged, and
    // the preview carries the voice and whether the /slop pass was attested.
    #[tokio::test]
    async fn a_held_send_is_checked_against_the_owners_voice_and_says_if_slop_ran() {
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/messages?q=", 200, json!({ "messages": [] })),
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
        ]);
        let (app, d, _r) = app_with(http.clone(), home.path());
        let db = rusqlite::Connection::open(d.path().join("email-api-test.db")).unwrap();
        db.execute("INSERT INTO crm_voices (id,sender,name,rules,created,updated) VALUES ('VOX-1','owner','Owner',?1,1,1)",
            [json!({"banned": ["circling back"], "channels": {"email/email": {"max_words": 40}}}).to_string()]).unwrap();
        let send = |body: Value| send_req(&app, "POST", "/api/email/send", Some(body), &[("x-amux-session", "proseware")]);
        let draft = json!({ "to": "pat.lee@example.com", "subject": "Update", "from": ACCT,
                            "body": "Just circling back on the drift report." });
        let (st, res) = send(draft.clone()).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        assert_eq!(res["code"], json!("email_voice"));
        assert!(res["error"].as_str().unwrap().contains("banned phrase: \"circling back\""), "{res}");
        let (_, lst) = send_req(&app, "GET", "/api/email/approvals", None, &[]).await;
        assert_eq!(lst["pending"].as_array().map(|a| a.len()), Some(0), "nothing parked: {lst}");

        let mut kept = draft.clone();
        kept["voice_override"] = json!("their subject line says circling back");
        let (st, res) = send(kept).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{res}");
        let v = &res["preview"]["voice"];
        assert_eq!((v["voice"].as_str(), v["flagged"].as_bool(), v["slop"].as_bool()), (Some("VOX-1"), Some(true), Some(false)), "{res}");
        assert_eq!(crate::api::crm_voice::card_line(v),
            "Voice: banned phrase: \"circling back\" (sent as written because: their subject line says circling back) · slop pass NOT attested");

        let (st, res) = send(json!({ "to": "bo@beta.io", "subject": "Drift", "from": ACCT, "slop": true,
                                     "body": "Saw your drift post. Curious how you catch it today?" })).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{res}");
        assert_eq!(crate::api::crm_voice::card_line(&res["preview"]["voice"]), "Voice: fits VOX-1 · slop pass attested");
    }

    #[tokio::test]
    async fn a_send_naming_no_worker_and_proving_no_owner_is_held() {
        // AMUX-3510 fail-closed (2026-11-19): an isolated worker sent with an
        // empty X-Amux-Session and its outside email went out at once.
        for hdrs in [vec![], vec![("x-amux-session", "")]] {
            let home = temp_home();
            let http = MockHttp::new(vec![
                ("GET", "/messages?q=", 200, json!({ "messages": [] })),
                ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
                ("POST", "/messages/send", 200, json!({ "id": "leak", "threadId": "t" })),
            ]);
            let (app, _d, _r) = app_with(http.clone(), home.path());
            let (st, res) = send_req(&app, "POST", "/api/email/send",
                Some(json!({ "to": "members@outside-club.com", "subject": "S", "body": "b", "from": ACCT })), &hdrs).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{hdrs:?}: {res}");
            assert_eq!(res["code"], json!("approval_required"));
            // mxp-presales, 2026-12-01: the caller is told at the call that it
            // named no worker, and how to name itself.
            assert_eq!(res["unattributed"], json!(true), "{res}");
            assert!(res["attribution_hint"].as_str().unwrap_or("").contains("amux email reply"), "{res}");
            assert!(http.calls.lock().unwrap().iter().all(|(m, u, _)| !(m == "POST" && u.contains("/send"))),
                "nothing reached the transport");
            let (_, lst) = send_req(&app, "GET", "/api/email/approvals", None, &[]).await;
            assert_eq!(lst["pending"][0]["session"], json!(UNATTRIBUTED_LANE), "held under its true name");
        }
    }

    #[tokio::test]
    async fn a_named_worker_held_draft_carries_no_attribution_hint() {
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/messages?q=", 200, json!({ "messages": [] })),
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
        ]);
        let (app, _d, _r) = app_with(http, home.path());
        let (st, res) = send_req(&app, "POST", "/api/email/send",
            Some(json!({ "to": "members@outside-club.com", "subject": "S", "body": "b", "from": ACCT })),
            &[("x-amux-session", "presales")]).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{res}");
        assert_eq!(res["code"], json!("approval_required"));
        assert_eq!(res["unattributed"], json!(false), "{res}");
        assert!(res["attribution_hint"].is_null(), "{res}");
    }

    #[tokio::test]
    async fn a_human_send_and_an_exempt_lane_still_flow() {
        // Human context (no worker origin): external sends flow — the
        // dashboard composer is the owner himself.
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/messages?q=", 200, json!({ "messages": [] })),
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "m9", "threadId": "t9" }),
            ),
        ]);
        let (app, _d, _r) = app_with(http, home.path());
        let (st, res) = send_req(
            &app,
            "POST",
            "/api/email/send",
            Some(
                json!({ "to": "ceo@customer.com", "subject": "Hi", "body": "b",
                         "from": ACCT, "force_new_thread": true }),
            ),
            &[("x-amux-ui-token", &crate::api::session_verbs::ui_token_of(None))],
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{res}");
        assert_eq!(res["id"], json!("m9"));

        // Exempt lane (server.env, the owner's one line): flows with its origin.
        let home2 = temp_home();
        std::fs::write(
            home2.path().join("server.env"),
            "AMUX_EMAIL_EXTERNAL_EXEMPT=gtm-ticker\n",
        )
        .unwrap();
        let http2 = MockHttp::new(vec![
            ("GET", "/messages?q=", 200, json!({ "messages": [] })),
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "m10", "threadId": "t10" }),
            ),
        ]);
        let (app2, _d2, _r2) = app_with(http2, home2.path());
        let (st, res) = send_req(
            &app2,
            "POST",
            "/api/email/send",
            Some(
                json!({ "to": "lead@prospect.com", "subject": "Hi", "body": "b",
                         "from": ACCT, "force_new_thread": true }),
            ),
            &[("x-amux-session", "gtm-ticker")],
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{res}");

        // First-class worker configuration: the same scoped key exposed in
        // Configurations reaches this actual send gate immediately.
        let home3 = temp_home();
        std::fs::create_dir_all(home3.path().join("sessions")).unwrap();
        std::fs::write(
            home3.path().join("sessions/campaign.env"),
            "AMUX_EMAIL_EXTERNAL_ALLOW=1\n",
        )
        .unwrap();
        let http3 = MockHttp::new(vec![
            ("GET", "/messages?q=", 200, json!({ "messages": [] })),
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "m11", "threadId": "t11" }),
            ),
        ]);
        let (app3, _d3, _r3) = app_with(http3, home3.path());
        let (st, res) = send_req(
            &app3,
            "POST",
            "/api/email/send",
            Some(
                json!({ "to": "lead@prospect.com", "subject": "Hi", "body": "b",
                         "from": ACCT, "force_new_thread": true }),
            ),
            &[("x-amux-session", "campaign")],
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{res}");
        assert_eq!(res["id"], json!("m11"));
    }

    /// AMUX-3698: a human can DISCARD a held draft, and it is recorded.
    ///
    /// The owner's screenshot is the specimen: his approvals banner held two of
    /// proseware's `example.invalid` gate probes and the only button was
    /// "Approve & send". The available moves were approve a worker's test email
    /// or wait an hour — ethos rule 3 on a human-facing surface.
    #[tokio::test]
    async fn a_held_draft_can_be_discarded_and_the_discard_is_audited() {
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "n", "threadId": "t" }),
            ),
        ]);
        let (app, _d, _r) = app_with(http, home.path());
        let (st, res) = send_req(
            &app,
            "POST",
            "/api/email/send",
            Some(
                json!({ "to": "gate-probe@example.invalid", "subject": "probe", "body": "b",
                         "from": ACCT, "force_new_thread": true }),
            ),
            &[("x-amux-session", "proseware")],
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "premise: held: {res}");
        let id = res["approval_id"]
            .as_str()
            .expect("approval_id")
            .to_string();

        let (st, ok) = send_req(
            &app,
            "POST",
            &format!("/api/email/reject/{id}"),
            Some(json!({ "reason": "worker probe, not a real send" })),
            &[("x-amux-approver", "dashboard")],
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        assert_eq!(ok["rejected"], json!(true), "{ok}");
        assert_eq!(ok["was_for_session"], json!("proseware"), "{ok}");

        // IT MUST NOT SEND. The whole point of a discard is that the draft dies
        // unsent, and the MockHttp queue above would have served a send.
        let log = crate::integrations::email::read_email_log(home.path(), 1, 50, "");
        let rows = log["log"].as_array().unwrap();
        assert!(
            !rows.iter().any(|r| r.get("approved") == Some(&json!(true))),
            "a discard must not release the draft: {rows:?}"
        );
        let rej = rows
            .iter()
            .find(|r| r.get("rejected") == Some(&json!(true)))
            .expect(
                "the discard must be a ledger row — 'why was this not sent' was \
                     unanswerable for ANY unsent draft before this",
            );
        assert_eq!(rej["rejected_by"], json!("dashboard"));
        assert_eq!(rej["reason"], json!("worker probe, not a real send"));

        // ONE-SHOT, and the follow-up says WHICH terminal state it reached
        // rather than enumerating three (the AUTOD-48 exculpation shape).
        let (st, e) = send_req(
            &app,
            "POST",
            &format!("/api/email/reject/{id}"),
            None,
            &[("x-amux-approver", "dashboard")],
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{e}");
        assert!(
            e["error"].as_str().unwrap().contains("DISCARDED"),
            "the directory knows which end it met — say it: {e}"
        );
        // AND IT NAMES WHO, rather than inventing a human (proseware, third
        // instance). The first version of this sentence read "a human rejected
        // it" — while the ledger row for a headerless discard correctly says
        // `rejected_by: "unidentified"`. The message asserted what the row
        // refuses to, and pointed at that row as proof.
        assert!(
            e["error"].as_str().unwrap().contains("'dashboard'"),
            "name the rejecter this doc actually recorded: {e}"
        );
        assert!(
            e["error"]
                .as_str()
                .unwrap()
                .contains("CLAIMED, not verified"),
            "and say the identity is unverified, because nothing here checked it: {e}"
        );

        // THE UNIDENTIFIED CASE, which is the one that produced the false
        // sentence: a headerless reject is permitted (it fails safe — refusing
        // to send destroys nothing that was going to be sent) and must NOT be
        // narrated as a human.
        let (st, res2) = send_req(
            &app,
            "POST",
            "/api/email/send",
            Some(
                json!({ "to": "someone@customer.com", "subject": "s2", "body": "b",
                         "from": ACCT, "force_new_thread": true }),
            ),
            &[("x-amux-session", "proseware")],
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{res2}");
        let id2 = res2["approval_id"].as_str().unwrap().to_string();
        let (st, _) = send_req(&app, "POST", &format!("/api/email/reject/{id2}"), None, &[]).await;
        assert_eq!(
            st,
            StatusCode::OK,
            "a headerless discard fails safe and is allowed"
        );
        let (_, e3) = send_req(&app, "POST", &format!("/api/email/reject/{id2}"), None, &[]).await;
        let msg = e3["error"].as_str().unwrap();
        assert!(
            !msg.contains("a human"),
            "NOBODY was identified — the sentence must not invent one: {msg}"
        );
        assert!(msg.contains("not known"), "say so plainly instead: {msg}");

        // AND APPROVE MUST REFUSE IT AFTERWARDS. A discarded draft that could
        // still be released would make the button a suggestion.
        let (st, e2) = send_req(
            &app,
            "POST",
            &format!("/api/email/approve/{id}"),
            None,
            &[("x-amux-approver", "dashboard")],
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{e2}");
    }

    /// AUTOD-48: the gate was bypassable in two calls by the lane it stops, and
    /// the bypass logged as human-approved.
    ///
    /// proseware's measurement against the live server, 743ms apart in one shell:
    ///
    /// ```text
    /// 12:51:06  POST /api/email/send      X-Amux-Session: proseware  -> 403, apr_5da6...
    /// 12:51:07  POST /api/email/approve/apr_5da6...   no headers    -> 200 approved:true
    /// ```
    ///
    /// The ledger row read `approved_by: "dashboard (no worker origin)"`. That
    /// is the half that matters: the send-path hole degrades to
    /// `session='unattributed'`, a flag a reader can act on, while this one
    /// produced an affirmative false exculpation. Anyone auditing the incident
    /// class would have read that row and cleared the lane.
    ///
    /// Every cell below is one of the seven variants proseware said they would
    /// probe the moment the binary was live. Cheaper to cover in one pass.
    /// A lane's send, HELD pending approval, with its approval id.
    ///
    /// Was a closure inside `approve_refuses_an_absent_or_self_named_approver`;
    /// lifted to module scope by AMUX-3699 so the contradiction test drives the
    /// same fixture rather than a second copy that could drift from it.
    async fn held(
        name: &'static str,
    ) -> (axum::Router, tempfile::TempDir, tempfile::TempDir, String) {
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "x", "threadId": "t" }),
            ),
        ]);
        let (app, d, _r) = app_with(http, home.path());
        let (st, res) = send_req(
            &app,
            "POST",
            "/api/email/send",
            Some(
                json!({ "to": "cto@customer.com", "subject": "Q", "body": "draft",
                         "from": ACCT, "force_new_thread": true }),
            ),
            &[("x-amux-session", name)],
        )
        .await;
        assert_eq!(
            st,
            StatusCode::FORBIDDEN,
            "premise: the send must be HELD: {res}"
        );
        let id = res["approval_id"]
            .as_str()
            .expect("approval_id")
            .to_string();
        (app, d, home, id)
    }

    /// GOVERNANCE PR 2. Who released a held send is a FINDING when the server
    /// verified it and a CLAIM when it did not, and the ledger says which.
    /// Enforce mode on a server with an owner credential refuses the claim,
    /// and the refusal leaves the draft pending for a person.
    // gtm-engine, 2026-11-30: an email that carries out a CRM touch marks the
    // touch done only once it leaves. A worker's send is held; the touch stays
    // open while it waits, a rejected one stays open, and the owner's release
    // approves and finishes it: done_at, an outbound interaction, the next step
    // planned. An unknown touch is refused before anything is held.
    #[tokio::test]
    async fn a_crm_touch_sent_by_email_is_done_only_when_the_email_leaves() {
        use crate::api::standing_approvals::tests::call;
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            ("POST", "/messages/send", 200, json!({ "id": "g1", "threadId": "t1" })),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("crm-email.db")).unwrap());
        let state = AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let ctx = Arc::new(EmailCtx {
            crm_store: Some(store.clone()),
            client: Arc::new(GmailClient::new(http.clone(), home.path().to_path_buf())),
            registry: Arc::new(IntegrationRegistry::new()),
        });
        let app = Router::new().nest("/api/email", routes_with(ctx)).with_state(state.clone());
        let mut crm_state = state.clone();
        crm_state.auth_token = Some("owner-secret".into());
        let crm = crate::api::crm::routes().merge(crate::api::crm_accounts::routes()).merge(crate::api::crm_agent::routes())
            .merge(crate::api::crm_outbound::routes()).with_state(crm_state);
        let owner = [("authorization", "Bearer owner-secret")];
        let w = [("x-amux-session", "gtm")];
        let (_, p) = call(&crm, "POST", "/contacts", &owner, Some(json!({"name": "Ada Lovelace", "email": "ada@customer.com"}))).await;
        let ada = p["id"].as_str().unwrap().to_string();
        let (_, sq) = call(&crm, "POST", "/sequences", &w, Some(json!({"name": "two emails", "steps": [
            {"day": 0, "channel": "email", "action": "email"}, {"day": 3, "channel": "email", "action": "email"}]}))).await;
        let seq = sq["id"].as_str().unwrap().to_string();
        let (_, e) = call(&crm, "POST", &format!("/sequences/{seq}/enroll"), &w, Some(json!({"contact_ids": [ada]}))).await;
        let touch = e["enrolled"][0]["touch_id"].as_str().unwrap().to_string();
        async fn touches(crm: &Router, ada: &str) -> Vec<Value> {
            let (_, t) = call(crm, "GET", &format!("/touches?contact_id={ada}"), &[("x-amux-session", "gtm")], None).await;
            t.as_array().unwrap().clone()
        }
        async fn send_for(app: &Router, touch: &str) -> (StatusCode, Value) {
            send_req(app, "POST", "/api/email/send", Some(json!({"to": "ada@customer.com", "subject": "Q", "body": "draft",
                "from": ACCT, "force_new_thread": true, "crm_touch_id": touch})), &[("x-amux-session", "gtm")]).await
        }

        // An unknown touch is refused before anything is held or sent.
        let (st, r) = send_for(&app, "TCH-nope").await;
        assert_eq!((st, r["code"].clone()), (StatusCode::BAD_REQUEST, json!("crm_touch_unknown")), "{r}");

        // Held: the touch is still open while the email waits.
        let (st, held) = send_for(&app, &touch).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "premise: a worker's external send is held: {held}");
        let first = held["approval_id"].as_str().unwrap().to_string();
        let t = touches(&crm, &ada).await;
        assert_eq!((t.len(), t[0]["status"].as_str()), (1, Some("planned")), "{t:?}");

        // Rejected: nothing is marked.
        let (st, r) = send_req(&app, "POST", &format!("/api/email/reject/{first}"), Some(json!({"reason": "no"})), &[("x-amux-approver", "dashboard")]).await;
        assert!(st.is_success(), "reject: {st} {r}");
        let t = touches(&crm, &ada).await;
        assert_eq!((t.len(), t[0]["status"].as_str()), (1, Some("planned")), "a rejected send marks nothing: {t:?}");

        // Released by the owner: the touch is approved by them and done, the
        // person has an outbound email, and step 2 is planned.
        let (_, held) = send_for(&app, &touch).await;
        let id = held["approval_id"].as_str().unwrap().to_string();
        let (st, ok) = send_req(&app, "POST", &format!("/api/email/approve/{id}"), None, &[("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        let t = touches(&crm, &ada).await;
        let done = t.iter().find(|x| x["id"] == touch.as_str()).unwrap();
        assert_eq!((done["status"].as_str(), done["approved_by"].as_str()), (Some("done"), Some("dashboard")), "{done}");
        assert!(done["done_at"].as_i64().unwrap_or(0) > 0, "{done}");
        assert!(t.iter().any(|x| x["step"] == 2 && x["status"] == "planned"), "the next step is planned: {t:?}");
        let out: i64 = store.read().unwrap().query_row(
            "SELECT COUNT(*) FROM crm_interactions WHERE contact_id=?1 AND direction='out' AND message_id=?2",
            [&ada, &format!("touch:{touch}")], |r| r.get(0)).unwrap();
        assert_eq!(out, 1, "one outbound interaction, so the funnel counts them contacted");
        // Owner, 12-09 (cohesion): the touch names the inbox it left from, and
        // the send log row names the touch, so the CRM's capture of that log
        // does not record the same email a second time on the person.
        assert_eq!(done["mailbox"].as_str(), Some(ACCT), "the touch names the inbox the email left from: {done}");
        let log = std::fs::read_to_string(crate::integrations::email::email_log_path(home.path())).unwrap_or_default();
        assert!(log.lines().any(|l| l.contains(&format!("\"crm_touch\":\"{touch}\""))), "the sent row names its touch: {log}");
        let log_path = crate::integrations::email::email_log_path(home.path());
        store.write_async(move |c| {
            c.execute("INSERT OR REPLACE INTO crm_capture_state (key,value) VALUES ('sent_offset','0')", [])?;
            crate::api::crm_agent::capture_sent(c, &log_path)?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();
        let outs: i64 = store.read().unwrap().query_row("SELECT COUNT(*) FROM crm_interactions WHERE contact_id=?1 AND direction='out'", [&ada], |r| r.get(0)).unwrap();
        assert_eq!(outs, 1, "the email shows once on the person: not again from the send log, and the rejected draft not at all");

        // A done touch is refused before a second email goes for it.
        let (st, r) = send_for(&app, &touch).await;
        assert_eq!((st, r["code"].clone()), (StatusCode::BAD_REQUEST, json!("crm_touch_already_done")), "{r}");

        // Owner, 12-04: CRM email from his own mailbox carries no visible
        // unsubscribe footer; no logged hold or send above has one.
        let log = std::fs::read_to_string(crate::integrations::email::email_log_path(home.path())).unwrap_or_default();
        assert!(log.contains("draft"), "premise: the sends are in the email log");
        assert!(!log.contains(crate::api::crm_email::UNSUBSCRIBE_FOOTER), "no footer on email sent from the owner's mailbox: {log}");
    }

    // gtm-campaigns, 2026-12-04: the owner approved six email touches in the
    // CRM and each was held a second time when its lane sent it. An approved
    // touch, due now, sent to its person with the approved words, goes out at
    // once and is done. Other words are held. A touch dated later is held so
    // the owner can still schedule its send.
    #[tokio::test]
    async fn an_owner_approved_crm_touch_is_not_held_a_second_time() {
        use crate::api::standing_approvals::tests::call;
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            ("POST", "/messages/send", 200, json!({ "id": "g1", "threadId": "t1" })),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("crm-touch-release.db")).unwrap());
        let state = AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let ctx = Arc::new(EmailCtx {
            crm_store: Some(store.clone()),
            client: Arc::new(GmailClient::new(http.clone(), home.path().to_path_buf())),
            registry: Arc::new(IntegrationRegistry::new()),
        });
        let app = Router::new().nest("/api/email", routes_with(ctx)).with_state(state.clone());
        let mut crm_state = state.clone();
        crm_state.auth_token = Some("owner-secret".into());
        let crm = crate::api::crm::routes().merge(crate::api::crm_accounts::routes()).merge(crate::api::crm_agent::routes())
            .with_state(crm_state);
        let words = "Hi Ada,\n\nquick question about your archive.";
        // One person per case: the CRM keeps one open touch per person and channel.
        async fn approved(crm: &Router, email: &str, body: &str, due: &str) -> String {
            let (_, p) = call(crm, "POST", "/contacts", &[("authorization", "Bearer owner-secret")], Some(json!({"name": "Ada Lovelace", "email": email}))).await;
            let person = p["id"].as_str().unwrap().to_string();
            let (_, t) = call(crm, "POST", "/touches", &[("x-amux-session", "gtm")], Some(json!({"contact_id": person,
                "channel": "email", "action": "email", "body": body, "due_date": due}))).await;
            let id = t["id"].as_str().unwrap_or_else(|| panic!("touch not created: {t}")).to_string();
            let (st, a) = call(crm, "POST", &format!("/touches/{id}/approve"), &[("authorization", "Bearer owner-secret")], None).await;
            assert_eq!(st, StatusCode::OK, "{a}");
            id
        }
        async fn send_for(app: &Router, to: &str, touch: &str, body: &str) -> (StatusCode, Value) {
            send_req(app, "POST", "/api/email/send", Some(json!({"to": to, "subject": "Q", "body": body,
                "from": ACCT, "force_new_thread": true, "crm_touch_id": touch})), &[("x-amux-session", "gtm")]).await
        }
        let status = |id: &str| -> String {
            store.read().unwrap().query_row("SELECT status FROM crm_touches WHERE id=?1", [id], |r| r.get(0)).unwrap()
        };
        let sends = |h: &MockHttp| h.calls.lock().unwrap().iter().filter(|c| c.1.contains("/messages/send")).count();

        // Approved and due now, the approved words: sent once, no second hold.
        let now = approved(&crm, "ada@customer.com", words, "").await;
        let (st, r) = send_for(&app, "ada@customer.com", &now, words).await;
        assert_eq!(st, StatusCode::OK, "{r}");
        assert!(r.get("approval_id").is_none(), "no second approval: {r}");
        assert_eq!(status(&now), "done");
        assert_eq!(sends(&http), 1);

        // Other words than the owner approved: held as before, still approved.
        let other = approved(&crm, "bo@customer.com", words, "").await;
        let (st, r) = send_for(&app, "bo@customer.com", &other, "Hi Ada, something else entirely.").await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{r}");
        assert_eq!(status(&other), "approved");

        // Dated tomorrow: held, and the owner schedules its send when approving it.
        let tomorrow = (chrono::Local::now() + chrono::Duration::days(1)).format("%Y-%m-%d").to_string();
        let later = approved(&crm, "cy@customer.com", words, &tomorrow).await;
        let (st, held) = send_for(&app, "cy@customer.com", &later, words).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "a touch dated later waits for its send time: {held}");
        let apr = held["approval_id"].as_str().unwrap().to_string();
        let at = chrono::Utc::now().timestamp() as f64 + 86_400.0;
        let (st, ok) = send_req(&app, "POST", &format!("/api/email/approve/{apr}"), Some(json!({"send_at": at})),
            &[("x-amux-approver", "dashboard")]).await;
        assert_eq!((st, ok["scheduled"].clone()), (StatusCode::OK, json!(true)), "{ok}");
        assert_eq!(status(&later), "approved", "scheduled, not sent yet");
        assert_eq!(sends(&http), 1, "only the due touch with the approved words left");
    }

    #[tokio::test]
    async fn a_proven_approver_is_recorded_as_verified_and_enforce_refuses_a_bare_name() {
        use crate::api::human_proof::{test_override, Mode, OWNER_PROOF_HEADER};
        fn ledger_row(home: &std::path::Path, id: &str) -> Value {
            let text = std::fs::read_to_string(crate::integrations::email::email_log_path(home)).unwrap_or_default();
            text.lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .rfind(|v| v["approval_id"] == json!(id) && v["approved"] == json!(true))
                .unwrap_or(Value::Null)
        }
        // The owner bearer, stamped by require_bearer: verified, named as such.
        let _g = test_override::set(Mode::Report, true);
        let (app, _d, home, id) = held("proseware").await;
        let (st, ok) = send_req(&app, "POST", &format!("/api/email/approve/{id}"), None,
            &[(OWNER_PROOF_HEADER, "1"), ("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        let row = ledger_row(home.path(), &id);
        assert_eq!(row["approved_by"], json!("owner-token"), "{row}");
        assert_eq!(row["approver_verified"], json!(true), "{row}");
        // A bare name with the check off: released, recorded as a claim.
        let _g = test_override::set(Mode::Off, true);
        let (app, _d, home, id) = held("proseware").await;
        let (st, ok) = send_req(&app, "POST", &format!("/api/email/approve/{id}"), None,
            &[("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        let row = ledger_row(home.path(), &id);
        assert_eq!((row["approved_by"].clone(), row["approver_verified"].clone()), (json!("dashboard"), json!(false)), "{row}");
        // The default: the bare name is refused, and the draft is still pending.
        let _g = test_override::set(Mode::Report, true);
        let (app, _d, _home, id) = held("proseware").await;
        let (st, e) = send_req(&app, "POST", &format!("/api/email/approve/{id}"), None,
            &[("x-amux-approver", "dashboard")]).await;
        assert_eq!((st, e["code"].clone()), (StatusCode::FORBIDDEN, json!("anonymous_refused")), "{e}");
        let (st, ok) = send_req(&app, "POST", &format!("/api/email/approve/{id}"), None,
            &[(OWNER_PROOF_HEADER, "1")]).await;
        assert_eq!(st, StatusCode::OK, "the refused draft stayed pending and the owner released it: {ok}");
        // Enforce on a server with NO owner credential cannot tell the owner
        // from anonymous, so it allows and counts rather than locking the
        // owner out.
        let _g = test_override::set(Mode::Enforce, false);
        let (app, _d, _home, id) = held("proseware").await;
        let (st, ok) = send_req(&app, "POST", &format!("/api/email/approve/{id}"), None,
            &[("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        test_override::clear();
    }

    /// Owner rule, 2026-12-09, over HTTP: a second held email to a waiting
    /// recipient is a 409 naming the waiting one; only the parking lane may
    /// withdraw it (another lane and the owner get 403); once withdrawn the
    /// recipient is free again.
    #[tokio::test]
    async fn one_waiting_email_per_recipient_and_the_parking_lane_withdraws() {
        use crate::api::human_proof::OWNER_PROOF_HEADER;
        let (app, _d, home, id) = held("gtm-campaigns").await;
        let send = |lane: &'static str, subject: &'static str| {
            let app = app.clone();
            async move {
                send_req(&app, "POST", "/api/email/send",
                    Some(json!({ "to": "CTO@Customer.com", "subject": subject, "body": "another",
                                 "from": ACCT, "force_new_thread": true })),
                    &[("x-amux-session", lane)]).await
            }
        };
        let (st, e) = send("gtm-ticker", "A different subject").await;
        assert_eq!((st, e["code"].clone()), (StatusCode::CONFLICT, json!("email_recipient_has_pending")), "{e}");
        assert_eq!((e["existing"]["approval_id"].as_str(), e["existing"]["session"].as_str(), e["existing"]["subject"].as_str()),
            (Some(id.as_str()), Some("gtm-campaigns"), Some("Q")), "{e}");
        assert_eq!(e["delivered"], json!(false));
        let withdraw = |hdrs: &'static [(&'static str, &'static str)]| {
            let app = app.clone();
            let id = id.clone();
            async move { send_req(&app, "POST", &format!("/api/email/approvals/{id}/withdraw"), None, hdrs).await }
        };
        let (st, e) = withdraw(&[("x-amux-session", "gtm-ticker")]).await;
        assert_eq!((st, e["code"].clone()), (StatusCode::FORBIDDEN, json!("not_your_draft")), "{e}");
        let (st, e) = withdraw(&[(OWNER_PROOF_HEADER, "1")]).await;
        assert_eq!((st, e["code"].clone()), (StatusCode::FORBIDDEN, json!("not_a_worker")), "{e}");
        let (st, ok) = withdraw(&[("x-amux-session", "gtm-campaigns")]).await;
        assert_eq!((st, ok["withdrawn"].clone()), (StatusCode::OK, json!(true)), "{ok}");
        let (st, e) = withdraw(&[("x-amux-session", "gtm-campaigns")]).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "after the decision: {e}");
        assert!(e["error"].as_str().unwrap_or("").contains("WITHDRAWN"), "{e}");
        // What a caller acts on says so too, with and without the ledger's row.
        for ledger in ["kept", "gone"] {
            if ledger == "gone" {
                std::fs::write(crate::integrations::email::email_log_path(home.path()), "").unwrap();
            }
            let (st, v) = send_req(&app, "GET", &format!("/api/email/approval/{id}"), None, &[]).await;
            assert_eq!((st, v["status"].as_str(), v["state"].as_str(), v["sent_at"].is_null()),
                (StatusCode::OK, Some("withdrawn"), Some("rejected"), true), "ledger {ledger}: {v}");
        }
        let (st, e) = send("gtm-ticker", "A different subject").await;
        assert_eq!((st, e["code"].clone()), (StatusCode::FORBIDDEN, json!("approval_required")), "recipient free again: {e}");
    }

    /// GOVERNANCE PR 6 (email_scope.rs): who may see and decide a held send,
    /// and a standing bypass leaves a receipt. One server, two workers' drafts.
    #[tokio::test]
    async fn held_email_is_scoped_to_the_proven_caller() {
        use crate::api::email_scope::test_override as scope_mode;
        use crate::api::human_proof::{test_override as proof_mode, Mode, OWNER_PROOF_HEADER};
        let _p = proof_mode::set(Mode::Report, true);
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            ("POST", "/messages/send", 200, json!({ "id": "sent1", "threadId": "t1" })),
            ("POST", "/messages/send", 200, json!({ "id": "sent2", "threadId": "t2" })),
        ]);
        let (app, _d, _r) = app_with(http.clone(), home.path());
        let hold = |lane: &'static str| {
            let app = app.clone();
            async move {
                let (st, res) = send_req(&app, "POST", "/api/email/send",
                    Some(json!({ "to": format!("cto-{lane}@customer.com"), "subject": "Q", "body": "draft",
                                 "from": ACCT, "force_new_thread": true })),
                    &[("x-amux-session", lane)]).await;
                assert_eq!(st, StatusCode::FORBIDDEN, "premise: held (one recipient per lane, since a person has one waiting email): {res}");
                res["approval_id"].as_str().unwrap().to_string()
            }
        };
        let a1 = hold("alpha").await;
        let b1 = hold("beta").await;
        let ids = |v: &Value| -> Vec<String> {
            v["pending"].as_array().unwrap().iter().map(|d| d["id"].as_str().unwrap_or("").to_string()).collect()
        };
        let list = "/api/email/approvals";

        // ENFORCE: a worker sees only its own drafts; another worker's
        // withdraw is refused and leaves the draft pending.
        let _s = scope_mode::set(Mode::Enforce);
        let (st, v) = send_req(&app, "GET", list, None, &[("x-amux-session", "alpha")]).await;
        assert_eq!((st, ids(&v)), (StatusCode::OK, vec![a1.clone()]), "{v}");
        let (st, e) = send_req(&app, "POST", &format!("/api/email/reject/{a1}"), None, &[("x-amux-session", "beta")]).await;
        assert_eq!((st, e["code"].clone()), (StatusCode::FORBIDDEN, json!("not_your_draft")), "{e}");
        // An app and an unproven caller see nothing.
        let (st, e) = send_req(&app, "GET", list, None, &[(crate::api::app_identity::ACTOR_HEADER, "app:e2e")]).await;
        assert_eq!((st, e["code"].clone()), (StatusCode::FORBIDDEN, json!("app_cannot_decide")), "{e}");
        let (st, e) = send_req(&app, "GET", list, None, &[]).await;
        assert_eq!((st, e["code"].clone()), (StatusCode::FORBIDDEN, json!("unproven_caller")), "{e}");
        let (st, e) = send_req(&app, "POST", &format!("/api/email/approve/{a1}"), None,
            &[(crate::api::app_identity::ACTOR_HEADER, "app:e2e"), ("x-amux-approver", "dashboard")]).await;
        assert_eq!((st, e["code"].clone()), (StatusCode::FORBIDDEN, json!("anonymous_refused")), "{e}");
        // With that check turned off, an app is still refused as an app.
        let _p = proof_mode::set(Mode::Off, true);
        let (st, e) = send_req(&app, "POST", &format!("/api/email/approve/{a1}"), None,
            &[(crate::api::app_identity::ACTOR_HEADER, "app:e2e"), ("x-amux-approver", "dashboard")]).await;
        assert_eq!((st, e["code"].clone()), (StatusCode::FORBIDDEN, json!("app_cannot_decide")), "{e}");
        let _p = proof_mode::set(Mode::Report, true);

        // REPORT: the worker's view is as before (both drafts), and counted.
        let _s = scope_mode::set(Mode::Report);
        let (st, v) = send_req(&app, "GET", list, None, &[("x-amux-session", "alpha")]).await;
        assert_eq!((st, ids(&v).len()), (StatusCode::OK, 2), "{v}");

        // A MEMBER SCOPED TO alpha: a human, not a worker (its member:<email>
        // session marker used to read as a worker origin), held to its scope.
        // An admin, since releasing mail takes one: the scope still limits it.
        let mut mh = HeaderMap::new();
        crate::api::org::stamp_member_headers(&mut mh, "m@example.com",
            &crate::api::org::MemberScope::Worker("alpha".into()));
        mh.insert("x-amux-local-member-admin", "1".parse().unwrap());
        let mh: Vec<(String, String)> = mh.iter()
            .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap().to_string())).collect();
        let mh: Vec<(&str, &str)> = mh.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let (st, v) = send_req(&app, "GET", list, None, &mh).await;
        assert_eq!((st, ids(&v)), (StatusCode::OK, vec![a1.clone()]), "{v}");
        let (st, e) = send_req(&app, "POST", &format!("/api/email/approve/{b1}"), None, &mh).await;
        assert_eq!((st, e["code"].clone()), (StatusCode::FORBIDDEN, json!("member_out_of_scope")),
            "a scoped member is limited even in report mode: {e}");
        let mut with_claim = mh.clone();
        with_claim.push(("x-amux-approver", "someone-else"));
        let (st, ok) = send_req(&app, "POST", &format!("/api/email/approve/{a1}"), None, &with_claim).await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        let sends = http.calls.lock().unwrap().iter().filter(|c| c.1.ends_with("/messages/send")).count();
        assert_eq!(sends, 1, "exactly one send, for the approved draft");
        let log = crate::integrations::email::read_email_log(home.path(), 1, 200, "");
        let row = log["log"].as_array().unwrap().iter()
            .find(|x| x["approval_id"] == json!(a1) && x["approved"] == json!(true)).cloned().unwrap_or(Value::Null);
        assert_eq!((row["approved_by"].clone(), row["approver_verified"].clone()),
            (json!("member:m@example.com"), json!(true)), "the proven member, not the claimed name: {row}");

        // The OWNER withdraws beta's draft: recorded as itself, verified.
        let (st, ok) = send_req(&app, "POST", &format!("/api/email/reject/{b1}"), None,
            &[(OWNER_PROOF_HEADER, "1"), ("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        let log = crate::integrations::email::read_email_log(home.path(), 1, 200, "");
        let row = log["log"].as_array().unwrap().iter()
            .find(|x| x["approval_id"] == json!(b1) && x["rejected"] == json!(true)).cloned().unwrap_or(Value::Null);
        assert_eq!((row["rejected_by"].clone(), row["approver_verified"].clone()), (json!("owner-token"), json!(true)), "{row}");

        // A STANDING BYPASS leaves a receipt naming its rule.
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join("sessions/gamma.env"), "AMUX_EMAIL_EXTERNAL_ALLOW=1\n").unwrap();
        let (st, res) = send_req(&app, "POST", "/api/email/send",
            Some(json!({ "to": "cto@customer.com", "subject": "Q", "body": "direct",
                         "from": ACCT, "force_new_thread": true })),
            &[("x-amux-session", "gamma")]).await;
        assert_eq!(st, StatusCode::OK, "the allowed send is not held: {res}");
        let log = crate::integrations::email::read_email_log(home.path(), 1, 200, "");
        let row = log["log"].as_array().unwrap().iter()
            .find(|x| x["hold_bypassed"] == json!(true)).cloned().unwrap_or(Value::Null);
        assert_eq!((row["session"].clone(), row["bypass_rule"].clone()),
            (json!("gamma"), json!("AMUX_EMAIL_EXTERNAL_ALLOW (worker gamma)")), "{row}");
        let db = rusqlite::Connection::open(_d.path().join("email-api-test.db")).unwrap();
        let (actor, rule): (String, String) = db.query_row(
            "SELECT actor, rule_id FROM _amux_policy_receipts WHERE action='email_external_bypass'",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((actor.as_str(), rule.as_str()), ("worker:gamma", "email-external-allow"));
        assert!(crate::api::email_scope::report()["bypass_uses"]["AMUX_EMAIL_EXTERNAL_ALLOW"].as_u64().unwrap_or(0) >= 1);
    }

    #[tokio::test]
    async fn approve_refuses_an_absent_or_self_named_approver() {
        // THE ORIGINAL BYPASS: no headers at all.
        let (app, _d, _h, id) = held("proseware").await;
        let (st, e) = send_req(&app, "POST", &format!("/api/email/approve/{id}"), None, &[]).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{e}");
        assert_eq!(e["code"], json!("approver_unidentified"), "{e}");

        // VARIANTS 1 and 3: emptiness must fail CLOSED, on every header that
        // participates. An empty `x-amux-session` reads as None to hdr_worker,
        // so before this fix it was a one-character bypass; an empty approver
        // must not satisfy the new check either.
        for hdrs in [
            vec![("x-amux-session", "")],
            vec![("x-amux-session", "   ")],
            vec![("x-amux-worker", "")],
            vec![("x-amux-approver", "")],
            vec![("x-amux-approver", "  ")],
            vec![("x-amux-session", ""), ("x-amux-approver", " ")],
        ] {
            let (app, _d, _h, id) = held("proseware").await;
            let (st, e) = send_req(
                &app,
                "POST",
                &format!("/api/email/approve/{id}"),
                None,
                &hdrs,
            )
            .await;
            assert_eq!(
                st,
                StatusCode::FORBIDDEN,
                "empty/blank must fail closed: {hdrs:?} -> {e}"
            );
            assert_eq!(e["code"], json!("approver_unidentified"), "{hdrs:?} -> {e}");
        }

        // VARIANT 5: creator may not be approver, even WITH a marker. The name
        // is not a secret, so this is the independent gate that survives the
        // marker being guessed or copied. Case-insensitive, because a name is
        // not a password and `Proseware` is the same lane.
        //
        // AND THE REFUSAL MUST NOT DESTROY THE DRAFT. The first version of this
        // check ran AFTER `consume`, so it burned the row it refused: any lane
        // could delete any pending draft by naming its creator back at the
        // server (the pending list hands out both), and a lane that
        // self-approved ONCE permanently destroyed the message a human was
        // meant to review. proseware bisected it — pending before=True,
        // after=FALSE — and nothing else in this file could have told us,
        // because the refusal wrote no ledger row either.
        for who in ["proseware", "Proseware"] {
            let (app, _d, _h, id) = held("proseware").await;
            let (st, e) = send_req(
                &app,
                "POST",
                &format!("/api/email/approve/{id}"),
                None,
                &[("x-amux-approver", who)],
            )
            .await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{who} -> {e}");
            assert_eq!(e["code"], json!("creator_cannot_approve"), "{who} -> {e}");

            // THE DRAFT SURVIVES. This is the cell that would have caught the
            // defect, and the one the original test could not: it asserts on
            // the SIDE EFFECT of a refusal, not on its status code.
            let (st2, ok) = send_req(
                &app,
                "POST",
                &format!("/api/email/approve/{id}"),
                None,
                &[("x-amux-approver", "dashboard")],
            )
            .await;
            assert_eq!(
                st2,
                StatusCode::OK,
                "a refused self-approval must leave the draft PENDING so a human can still \
                 release it — {who} -> {ok}"
            );
        }

        // THE CONTROL, and without it every cell above passes against a gate
        // that refuses everything and no mail could ever be released.
        let (app, _d, _h, id) = held("proseware").await;
        let (st, ok) = send_req(
            &app,
            "POST",
            &format!("/api/email/approve/{id}"),
            None,
            &[("x-amux-approver", "dashboard")],
        )
        .await;
        assert_eq!(
            st,
            StatusCode::OK,
            "a NAMED approver who is not the creator must succeed: {ok}"
        );
        assert_eq!(ok["approved"], json!(true), "{ok}");
    }

    /// AMUX-3699: the worker-origin refusal must cover EVERY header spelling
    /// `hdr_worker` knows, or it narrows silently and the bypass widens.
    ///
    /// WHAT INVESTIGATING THIS CARD ACTUALLY FOUND. The card's residual reads
    /// "the two-call bypass becomes a three-header bypass: a lane sends
    /// `X-Amux-Approver: dashboard` and the creator check passes because
    /// `proseware != dashboard`". True as far as it goes, and it understates one
    /// guard: AMUX-3510 refuses ANY request carrying a worker origin, at the
    /// top of `approve`, before the approver is even read. So a lane cannot
    /// merely add a third header — it must also SUPPRESS its own origin. Two
    /// independent things, not one.
    ///
    /// That is still not a boundary (a lane omits headers at will, and this is
    /// self-attestation in both directions), which is why the card stays open
    /// against a precondition amux does not have. But the guard that DOES
    /// exist is worth keeping honest, and it was covered for exactly one of the
    /// two header names `hdr_worker` reads.
    ///
    /// The list is asserted against `hdr_worker` itself rather than restated,
    /// so a third origin header added there fails HERE instead of quietly
    /// creating a spelling the refusal does not see.
    #[tokio::test]
    async fn the_worker_origin_refusal_covers_every_header_hdr_worker_reads() {
        // The guard's own source of truth. A restated copy could drift from the
        // function it is supposed to mirror, which is how a view and its
        // mechanism disagree (ethos rule 1).
        for spelling in ["x-amux-worker", "x-amux-session"] {
            let mut h = HeaderMap::new();
            h.insert(spelling, "proseware".parse().unwrap());
            assert_eq!(
                hdr_worker(&h).as_deref(),
                Some("proseware"),
                "premise: hdr_worker reads {spelling}"
            );

            let (app, _d, _home, id) = held("proseware").await;
            let (st, e) = send_req(
                &app,
                "POST",
                &format!("/api/email/approve/{id}"),
                None,
                // The full bypass attempt: assert a human identity AND carry
                // the origin. The origin is what must stop it.
                &[("x-amux-approver", "dashboard"), (spelling, "proseware")],
            )
            .await;
            assert_eq!(
                st,
                StatusCode::FORBIDDEN,
                "a lane claiming to be the dashboard while stamping {spelling} must be \
                 refused, not merely logged: {e}"
            );
            assert_eq!(e["code"], json!("worker_cannot_approve"), "{spelling}: {e}");
        }

        // THE CONTROL. Without it, a guard that refused every approval would
        // pass both cells above and no mail could ever be released — and the
        // residual this card documents would read as closed when it is not.
        let (app, _d, _home, id) = held("proseware").await;
        let (st, ok) = send_req(
            &app,
            "POST",
            &format!("/api/email/approve/{id}"),
            None,
            &[("x-amux-approver", "dashboard")], // a browser sends no origin
        )
        .await;
        assert_eq!(
            st,
            StatusCode::OK,
            "an origin-less caller claiming to be the dashboard still succeeds — that IS the \
             open residual, and asserting it stops this test reading as a boundary: {ok}"
        );
    }

    /// A signed-in member is a person (sandbox, 2026-11-12). The member
    /// middleware stamps `x-amux-session: member:<email>` beside its verified
    /// marker, and reading that stamp as a lane refused the owner's own Approve with
    /// `worker_cannot_approve`. This router has no middleware, so the headers
    /// below arrive exactly as the middleware leaves them on a member's request.
    #[tokio::test]
    async fn an_admin_member_approves_a_plain_member_cannot_and_a_bare_stamp_is_a_lane() {
        const MEMBER: [(&str, &str); 3] = [
            ("x-amux-local-member-verified", "1"),
            ("x-amux-local-member-actor", "member:doron@x.com"),
            ("x-amux-session", "member:doron@x.com"),
        ];
        const ADMIN: [(&str, &str); 4] = [
            ("x-amux-local-member-verified", "1"),
            ("x-amux-local-member-actor", "member:owner@x.com"),
            ("x-amux-session", "member:owner@x.com"),
            ("x-amux-local-member-admin", "1"),
        ];
        // A plain member sees the draft but cannot release it, and it stays pending.
        let (app, _d, home, id) = held("proseware").await;
        let (st, e) =
            send_req(&app, "POST", &format!("/api/email/approve/{id}"), None, &MEMBER).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{e}");
        assert_eq!(e["code"], json!("member_not_admin"), "{e}");

        let (st, ok) =
            send_req(&app, "POST", &format!("/api/email/approve/{id}"), None, &ADMIN).await;
        assert_eq!(st, StatusCode::OK, "an admin member releases the same draft: {ok}");
        let log = crate::integrations::email::read_email_log(home.path(), 1, 50, "");
        let row = log["log"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .find(|x| x.get("approved") == Some(&json!(true)))
            .expect("the release is in the ledger");
        assert_eq!(row["approved_by"], json!("member:owner@x.com"));
        assert_eq!(row["approver_verified"], json!(true), "proven by the marker, not claimed");
        assert_eq!(row["session"], json!("proseware"), "the draft stays the worker's");

        // The stamp WITHOUT the marker is something a lane can send: still a lane.
        let (app, _d, _h, id) = held("proseware").await;
        let (st, e) = send_req(
            &app,
            "POST",
            &format!("/api/email/approve/{id}"),
            None,
            &[("x-amux-session", "member:owner@x.com"), ("x-amux-approver", "dashboard")],
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{e}");
        assert_eq!(e["code"], json!("worker_cannot_approve"), "{e}");

        // A member writing an outside email from the dashboard sends it; only a
        // lane's is held.
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            ("POST", "/messages/send", 200, json!({ "id": "m1", "threadId": "t1" })),
        ]);
        let (app, _d, _r) = app_with(http, home.path());
        let (st, res) = send_req(
            &app,
            "POST",
            "/api/email/send",
            Some(json!({ "to": "cto@customer.com", "subject": "Q", "body": "hi",
                         "from": ACCT, "force_new_thread": true })),
            &MEMBER,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "a member's own send is not held for approval: {res}");
    }

    /// The worker that queued a held email edits it before approval
    /// (owner, 2026-12-02). Only that worker may; an Approve made on the
    /// earlier words is refused and leaves the draft pending; the release
    /// sends the edited words; a scheduled draft can no longer be edited.
    #[tokio::test]
    async fn a_repeat_parked_with_a_reason_goes_out_only_on_the_owners_override() {
        // AF-1812 (gtm-campaigns, PPL-13500): the worker passed resend_reason and
        // the repeat was approved like any draft. Now the reason only parks it,
        // with every channel's sends beside it, and approve needs the override.
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            ("POST", "/messages/send", 200, json!({ "id": "rp1", "threadId": "tr1" })),
        ]);
        let (app, _d, _r) = app_with(http.clone(), home.path());
        let hour_ago = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        crate::integrations::email::email_log(home.path(), json!({"ts": hour_ago, "endpoint": "send", "via": "gmail",
            "to": "joel@customer.com", "subject": "Following up", "session": "gtm-campaigns"}));
        let draft = json!({ "to": "joel@customer.com", "subject": "Following up", "body": "Any thoughts?",
                            "from": ACCT, "force_new_thread": true });
        let (st, e) = send_req(&app, "POST", "/api/email/send", Some(draft.clone()), &[("x-amux-session", "gtm-campaigns")]).await;
        assert_eq!((st, e["code"].as_str()), (StatusCode::CONFLICT, Some("email_already_sent")), "{e}");
        let mut with_reason = draft.clone();
        with_reason["resend_reason"] = json!("he asked for the deck again");
        let (st, res) = send_req(&app, "POST", "/api/email/send", Some(with_reason), &[("x-amux-session", "gtm-campaigns")]).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "parked for the owner: {res}");
        let apr = res["approval_id"].as_str().unwrap().to_string();
        let doc = crate::api::email_approval::peek(home.path(), &apr).unwrap();
        assert_eq!(doc["preview"]["repeats"].as_array().map(Vec::len), Some(1), "{doc}");
        assert!(doc["preview"]["sent_elsewhere"]["sends"].as_array().is_some(), "every channel rides along: {doc}");
        let sends = |h: &MockHttp| h.calls.lock().unwrap().iter().filter(|c| c.1.contains("/messages/send")).count();
        let path = format!("/api/email/approve/{apr}");
        let (st, e) = send_req(&app, "POST", &path, Some(json!({})), &[("x-amux-approver", "dashboard")]).await;
        assert_eq!((st, e["code"].as_str()), (StatusCode::CONFLICT, Some("repeat_needs_override")), "{e}");
        assert_eq!(sends(&http), 0, "a plain approve sends nothing");
        let (st, ok) = send_req(&app, "POST", &path, Some(json!({ "override_duplicate": true })),
            &[("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        assert_eq!(sends(&http), 1, "the owner's override sends it");
    }

    #[tokio::test]
    async fn the_drafting_worker_edits_its_held_email_and_a_stale_approve_is_refused() {
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            ("POST", "/messages/send", 200, json!({ "id": "ed1", "threadId": "te1" })),
        ]);
        let (app, _d, _r) = app_with(http.clone(), home.path());
        let (st, res) = send_req(&app, "POST", "/api/email/send",
            Some(json!({ "to": "cto@customer.com", "subject": "Pilot", "body": "Thursday works",
                         "from": ACCT, "force_new_thread": true })),
            &[("x-amux-session", "proseware")]).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        let apr = res["approval_id"].as_str().unwrap().to_string();
        let edit = format!("/api/email/approvals/{apr}/edit");
        let (_, lst) = send_req(&app, "GET", "/api/email/approvals", None, &[]).await;
        assert_eq!(lst["pending"][0]["rev"], json!(0), "{lst}");

        // Another worker, an unidentified caller and an empty body are refused.
        let (st, e) = send_req(&app, "POST", &edit, Some(json!({ "body": "hijack" })),
            &[("x-amux-session", "other-lane")]).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(e["code"], json!("not_the_drafting_worker"));
        let (st, _) = send_req(&app, "POST", &edit, Some(json!({ "body": "hijack" })), &[]).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        let (st, _) = send_req(&app, "POST", &edit, Some(json!({ "body": "  " })),
            &[("x-amux-session", "proseware")]).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // The drafting worker's edit lands, bumps the revision, sends nothing.
        let (st, ok) = send_req(&app, "POST", &edit, Some(json!({ "body": "Friday works" })),
            &[("x-amux-session", "proseware")]).await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        assert_eq!(ok["rev"], json!(1));
        assert_eq!(ok["unchanged"], json!(false));
        let sends = |h: &MockHttp| h.calls.lock().unwrap().iter().filter(|c| c.1.contains("/messages/send")).count();
        assert_eq!(sends(&http), 0);
        let (_, lst) = send_req(&app, "GET", "/api/email/approvals", None, &[]).await;
        let row = &lst["pending"][0];
        assert_eq!(row["rev"], json!(1));
        assert_eq!(row["review"]["body"], json!("Friday works"));
        assert_eq!(row["preview"]["body"], json!("Friday works"));
        assert_eq!(row["edits"][0]["by"], json!("proseware"));
        assert!(row["edits"][0].get("before").is_none(), "earlier bodies stay out of the list");
        let doc = crate::api::email_approval::peek(home.path(), &apr).unwrap();
        assert_eq!(doc["edits"][0]["before"], json!("Thursday works"), "kept for the audit");

        // Approve and Schedule made on revision 0 are refused; the draft stays pending.
        let path = format!("/api/email/approve/{apr}");
        let (st, e) = send_req(&app, "POST", &path, Some(json!({ "rev": 0 })),
            &[("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::CONFLICT, "{e}");
        assert_eq!(e["code"], json!("draft_edited_since_viewed"));
        assert_eq!(e["rev"], json!(1));
        let later = crate::config::now_f64() + 3600.0;
        let (st, _) = send_req(&app, "POST", &path, Some(json!({ "rev": 0, "send_at": later })),
            &[("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(sends(&http), 0);
        assert!(crate::api::email_approval::peek(home.path(), &apr).is_some(), "still pending");

        // Schedule on the current revision; the worker can no longer edit it.
        let (st, ok) = send_req(&app, "POST", &path, Some(json!({ "rev": 1, "send_at": later })),
            &[("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        let (st, e) = send_req(&app, "POST", &edit, Some(json!({ "body": "after the decision" })),
            &[("x-amux-session", "proseware")]).await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(e["code"], json!("already_scheduled"));

        // Approve now on the current revision sends the worker's edited words.
        let (st, ok) = send_req(&app, "POST", &path, Some(json!({ "rev": 1 })),
            &[("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        assert_eq!(sends(&http), 1);
        let log = crate::integrations::email::read_email_log(home.path(), 1, 50, "");
        let rows = log["log"].as_array().unwrap();
        let sent = rows.iter().find(|x| x.get("approved") == Some(&json!(true))).expect("a send row");
        assert_eq!(sent["body_preview"], json!("Friday works"));
        assert!(rows.iter().any(|x| x["endpoint"] == json!("edit") && x["edited_by"] == json!("proseware")));
        assert!(rows.iter().any(|x| x["blocked"] == json!("draft_edited_since_viewed")));
        // Released: an edit now finds nothing pending.
        let (st, _) = send_req(&app, "POST", &edit, Some(json!({ "body": "too late" })),
            &[("x-amux-session", "proseware")]).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    /// Schedule instead of send (owner, 2026-11-08). The human's Schedule keeps
    /// the draft pending and sends nothing; the job releases it once, at its
    /// time, with the approver and the edit it was scheduled with.
    #[tokio::test]
    async fn a_scheduled_approval_sends_once_at_its_time_with_its_edit() {
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            ("POST", "/messages/send", 200, json!({ "id": "sch1", "threadId": "ts1" })),
        ]);
        let (app, _d, _r) = app_with(http.clone(), home.path());
        let ctx = Arc::new(EmailCtx {
            crm_store: None,
            client: Arc::new(GmailClient::new(http.clone(), home.path().to_path_buf())),
            registry: Arc::new(IntegrationRegistry::new()),
        });
        let (st, res) = send_req(&app, "POST", "/api/email/send",
            Some(json!({ "to": "cto@customer.com", "subject": "Q", "body": "draft",
                         "from": ACCT, "force_new_thread": true })),
            &[("x-amux-session", "proseware")]).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        let apr = res["approval_id"].as_str().unwrap().to_string();
        let now = crate::config::now_f64();
        let path = format!("/api/email/approve/{apr}");

        // A worker cannot schedule, and a time in the past is refused.
        let (st, e) = send_req(&app, "POST", &path, Some(json!({ "send_at": now + 600.0 })),
            &[("x-amux-session", "proseware")]).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(e["code"], json!("worker_cannot_approve"));
        let (st, _) = send_req(&app, "POST", &path, Some(json!({ "send_at": now - 5.0 })),
            &[("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        let (st, ok) = send_req(&app, "POST", &path,
            Some(json!({ "send_at": now + 3600.0, "body": "edited words" })),
            &[("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        assert_eq!(ok["scheduled"], json!(true));
        assert_eq!(ok["delivered"], json!(false));
        let sends = |h: &MockHttp| h.calls.lock().unwrap().iter().filter(|c| c.1.contains("/messages/send")).count();
        assert_eq!(sends(&http), 0, "scheduling sends nothing");

        // Still pending, marked scheduled, showing the words that will go out.
        let list = crate::api::email_approval::list_pending(home.path());
        let row = list.iter().find(|r| r["id"] == json!(apr)).expect("still pending");
        assert_eq!(row["scheduled"]["send_at"].as_f64(), Some(now + 3600.0));
        assert_eq!(row["scheduled"]["edited"], json!(true));
        assert!(row["scheduled"].get("body").is_none(), "the edit stays out of `scheduled`");
        assert_eq!(row["review"]["body"], json!("edited words"));
        // It no longer waits for a decision: the approvals list carries it
        // under `scheduled`, not `pending`.
        let (_, lst) = send_req(&app, "GET", "/api/email/approvals", None, &[]).await;
        assert!(lst["pending"].as_array().unwrap().iter().all(|r| r["id"] != json!(apr)), "{lst}");
        assert_eq!(lst["scheduled"][0]["id"], json!(apr), "{lst}");
        assert_eq!(lst["scheduled"][0]["scheduled"]["send_at"].as_f64(), Some(now + 3600.0));

        // Not due yet: nothing goes out.
        assert_eq!(crate::runtime_jobs::email_scheduled_send::tick_with(ctx.clone(), home.path(), now + 60.0).await, 0);
        assert_eq!(sends(&http), 0);

        // Due: it goes out once, with the edit, attributed to the approver.
        assert_eq!(crate::runtime_jobs::email_scheduled_send::tick_with(ctx.clone(), home.path(), now + 3601.0).await, 1);
        assert_eq!(sends(&http), 1);
        assert_eq!(crate::runtime_jobs::email_scheduled_send::tick_with(ctx.clone(), home.path(), now + 3700.0).await, 0,
            "one-shot: a released schedule never fires again");
        assert_eq!(sends(&http), 1);
        assert!(crate::api::email_approval::list_pending(home.path()).iter().all(|r| r["id"] != json!(apr)));
        let log = crate::integrations::email::read_email_log(home.path(), 1, 50, "");
        let sent = log["log"].as_array().unwrap().iter()
            .find(|x| x.get("approved") == Some(&json!(true))).expect("a send row");
        assert_eq!(sent["approved_by"], json!("dashboard"));
        assert_eq!(sent["approver_edited"], json!(true));
        assert_eq!(sent["body_preview"], json!("edited words"));
        assert_eq!(sent["scheduled_for"].as_f64(), Some(now + 3600.0));
        assert_eq!(sent["session"], json!("proseware"));
        assert!(log["log"].as_array().unwrap().iter().any(|x| x.get("scheduled") == Some(&json!(true))),
            "the schedule itself is a ledger row");
    }

    /// A held draft keeps its attachment however it is released: approved as
    /// is, approved with the approver's edit, and scheduled (with an edit) then
    /// released by the job. Each sent MIME carries the file part. The approval
    /// card previews the same bytes through its route, sandboxed.
    /// A file attached by path is kept when the send is held: gone from disk
    /// before approval, the preview and the release both still have its bytes.
    /// A path that cannot be read is refused at the hold.
    #[tokio::test]
    async fn a_held_path_attachment_is_kept_when_its_file_goes() {
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            ("POST", "/messages/send", 200, json!({ "id": "pa1", "threadId": "tp1" })),
        ]);
        let (app, _d, _r) = app_with(http.clone(), home.path());
        let file = home.path().join("deck.pdf");
        let pdf = b"%PDF-1.4 the deck the owner approves".to_vec();
        std::fs::write(&file, &pdf).unwrap();
        let (st, res) = send_req(&app, "POST", "/api/email/send",
            Some(json!({ "to": "cto@customer.com", "subject": "Deck", "body": "Attached.", "from": ACCT,
                         "force_new_thread": true, "attachments": [{ "path": file.to_string_lossy() }] })),
            &[("x-amux-session", "gtm-engine")]).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{res}");
        let apr = res["approval_id"].as_str().unwrap().to_string();
        std::fs::remove_file(&file).unwrap();

        let res = app.clone().oneshot(Request::builder().uri(format!("/api/email/approvals/{apr}/attachments/0"))
            .body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "the preview still has the file");
        assert_eq!(&axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap()[..], &pdf[..]);
        let (st, ok) = send_req(&app, "POST", &format!("/api/email/approve/{apr}"), None,
            &[("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        let call = http.calls.lock().unwrap().iter().find(|c| c.1.contains("/messages/send")).cloned().unwrap();
        let mime = String::from_utf8(crate::integrations::email::base64url_decode(call.2.unwrap()["raw"].as_str().unwrap()).unwrap()).unwrap();
        assert!(mime.contains("filename=\"deck.pdf\""), "{mime}");
        assert!(mime.replace("\r\n", "").contains(&base64::engine::general_purpose::STANDARD.encode(&pdf)));

        let (st, e) = send_req(&app, "POST", "/api/email/send",
            Some(json!({ "to": "cto@customer.com", "subject": "y", "body": "y", "from": ACCT, "force_new_thread": true,
                         "attachments": [{ "path": "/nonexistent/deck.pdf" }] })),
            &[("x-amux-session", "gtm-engine")]).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "refused at the hold: {e}");
    }

    #[tokio::test]
    async fn a_released_draft_still_carries_its_attachment() {
        let home = temp_home();
        let mut script = Vec::new();
        for _ in 0..3 {
            script.push(("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })));
            script.push(("POST", "/messages/send", 200, json!({ "id": "att", "threadId": "ta" })));
        }
        let http = MockHttp::new(script);
        let (app, _d, _r) = app_with(http.clone(), home.path());
        let ctx = Arc::new(EmailCtx {
            crm_store: None,
            client: Arc::new(GmailClient::new(http.clone(), home.path().to_path_buf())),
            registry: Arc::new(IntegrationRegistry::new()),
        });
        let pdf = b"%PDF-1.4 quote";
        let b64 = base64::engine::general_purpose::STANDARD.encode(pdf);
        let hold = |subject: &'static str| {
            let (app, b64) = (app.clone(), b64.clone());
            async move {
                let (st, res) = send_req(&app, "POST", "/api/email/send",
                    Some(json!({ "to": "cto@customer.com", "subject": subject, "body": "draft", "from": ACCT,
                                 "force_new_thread": true,
                                 "attachments": [{ "filename": "quote.pdf", "content_base64": b64 }] })),
                    &[("x-amux-session", "gtm-engine")]).await;
                assert_eq!(st, StatusCode::FORBIDDEN, "{res}");
                res["approval_id"].as_str().unwrap().to_string()
            }
        };
        let last_mime = |h: &MockHttp| {
            let calls = h.calls.lock().unwrap();
            let body = calls.iter().rev().find(|c| c.1.contains("/messages/send")).and_then(|c| c.2.clone()).expect("a send");
            String::from_utf8(crate::integrations::email::base64url_decode(body["raw"].as_str().unwrap()).unwrap()).unwrap()
        };
        let carries = |mime: &str| mime.contains("filename=\"quote.pdf\"") && mime.contains(&b64);

        // The card previews the held file: its bytes, typed, sandboxed.
        let plain = hold("as is").await;
        let res = app.clone().oneshot(Request::builder().uri(format!("/api/email/approvals/{plain}/attachments/0"))
            .body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()["content-type"], "application/pdf");
        assert_eq!(res.headers()["content-security-policy"], "sandbox");
        assert_eq!(res.headers()["x-content-type-options"], "nosniff");
        assert_eq!(&axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap()[..], pdf);
        let (st, _) = send_req(&app, "GET", &format!("/api/email/approvals/{plain}/attachments/1"), None, &[]).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let (st, _) = send_req(&app, "GET", "/api/email/approvals/apr_0000000000000000/attachments/0", None, &[]).await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // Approved as is.
        let (st, ok) = send_req(&app, "POST", &format!("/api/email/approve/{plain}"), None, &[("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        assert!(carries(&last_mime(&http)), "approved as is: {}", last_mime(&http));

        // Approved with the approver's edit to the body.
        let edited = hold("edited").await;
        let (st, ok) = send_req(&app, "POST", &format!("/api/email/approve/{edited}"),
            Some(json!({ "body": "edited words" })), &[("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        let mime = last_mime(&http);
        assert!(carries(&mime) && mime.contains(&base64::engine::general_purpose::STANDARD.encode("edited words")), "approved with an edit: {mime}");

        // Scheduled with an edit, then released by the job at its time.
        let later = hold("scheduled").await;
        let now = crate::config::now_f64();
        let (st, ok) = send_req(&app, "POST", &format!("/api/email/approve/{later}"),
            Some(json!({ "send_at": now + 600.0, "body": "scheduled words" })), &[("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        let row = crate::api::email_approval::list_pending(home.path()).into_iter().find(|r| r["id"] == json!(later)).unwrap();
        assert_eq!(row["review"]["attachments"][0]["filename"], json!("quote.pdf"), "the Scheduled folder names it too");
        assert_eq!(crate::runtime_jobs::email_scheduled_send::tick_with(ctx.clone(), home.path(), now + 601.0).await, 1);
        let mime = last_mime(&http);
        assert!(carries(&mime) && mime.contains(&base64::engine::general_purpose::STANDARD.encode("scheduled words")), "scheduled release: {mime}");
    }

    /// A scheduled release that fails goes back to plain pending: left
    /// scheduled, the job would retry it every tick.
    #[tokio::test]
    async fn a_failed_scheduled_release_waits_for_a_human_again() {
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            ("POST", "/messages/send", 400, json!({ "error": { "message": "Invalid To header" } })),
        ]);
        let (app, _d, _r) = app_with(http.clone(), home.path());
        let ctx = Arc::new(EmailCtx {
            crm_store: None,
            client: Arc::new(GmailClient::new(http.clone(), home.path().to_path_buf())),
            registry: Arc::new(IntegrationRegistry::new()),
        });
        let (_, res) = send_req(&app, "POST", "/api/email/send",
            Some(json!({ "to": "cto@customer.com", "subject": "Q", "body": "draft",
                         "from": ACCT, "force_new_thread": true })),
            &[("x-amux-session", "proseware")]).await;
        let apr = res["approval_id"].as_str().unwrap().to_string();
        let now = crate::config::now_f64();
        let (st, _) = send_req(&app, "POST", &format!("/api/email/approve/{apr}"),
            Some(json!({ "send_at": now + 60.0, "body": "kept words" })), &[("x-amux-approver", "dashboard")]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(crate::runtime_jobs::email_scheduled_send::tick_with(ctx.clone(), home.path(), now + 61.0).await, 0);
        let list = crate::api::email_approval::list_pending(home.path());
        let row = list.iter().find(|r| r["id"] == json!(apr)).expect("pending again after the failure");
        assert!(row.get("scheduled").is_none(), "no longer scheduled: {row}");
        assert!(row.get("schedule_failed").is_some());
        // The approver's edit survives the failure: it is now the draft.
        assert_eq!(row["review"]["body"], json!("kept words"));
        assert_eq!(row["schedule_failed"]["edit_kept"], json!(true));
        assert!(crate::api::email_approval::due_scheduled(home.path(), now + 9999.0).is_empty());
    }

    #[tokio::test]
    async fn approve_is_human_only_one_shot_and_audited() {
        let home = temp_home();
        let http = MockHttp::new(vec![
            ("GET", "/settings/sendAs", 200, json!({ "sendAs": [] })),
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "rel1", "threadId": "tr1" }),
            ),
        ]);
        let (app, _d, _r) = app_with(http, home.path());
        let (st, res) = send_req(
            &app,
            "POST",
            "/api/email/send",
            Some(
                json!({ "to": "cto@customer.com", "subject": "Q", "body": "draft",
                         "from": ACCT, "force_new_thread": true }),
            ),
            &[("x-amux-session", "proseware")],
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        let apr = res["approval_id"].as_str().unwrap().to_string();

        // A worker cannot approve — its own or anyone's (the exact loop the
        // gate exists to break).
        let (st, e) = send_req(
            &app,
            "POST",
            &format!("/api/email/approve/{apr}"),
            None,
            &[("x-amux-session", "proseware")],
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(e["code"], json!("worker_cannot_approve"));

        // THE HUMAN RELEASE NAMES ITSELF (AUTOD-48). This call used to send NO
        // headers and expect 200 — so the cell named "approve_is_human_only"
        // was, precisely, the assertion that an unidentified caller is a human.
        // It certified the bypass for as long as it was green.
        //
        // Kept and corrected rather than deleted: the rest of what it pins
        // (frozen draft released, both halves audited, one-shot) is real and
        // still worth having. `approve_refuses_an_absent_or_self_named_approver`
        // covers the refusals.
        let (st, ok) = send_req(
            &app,
            "POST",
            &format!("/api/email/approve/{apr}"),
            None,
            &[("x-amux-approver", "dashboard")],
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{ok}");
        assert_eq!(ok["approved"], json!(true));
        assert_eq!(ok["id"], json!("rel1"));
        assert_eq!(ok["sent_for_session"], json!("proseware"));
        let log = crate::integrations::email::read_email_log(home.path(), 1, 50, "");
        let sent = log["log"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x.get("approved") == Some(&json!(true)))
            .expect("the approved send must be a ledger row");
        assert_eq!(sent["approval_id"], json!(apr));
        assert_eq!(
            sent["session"],
            json!("proseware"),
            "the AUTHOR stays on the row"
        );
        // The ledger records the CLAIM and says it is unverified. It used to
        // assert "dashboard (no worker origin)" on the strength of an absence,
        // which was an affirmative false exculpation in AUTOD-48's specimen.
        assert_eq!(
            sent["approved_by"],
            json!("dashboard"),
            "the claim, verbatim"
        );
        assert_eq!(
            sent["approver_verified"],
            json!(false),
            "nothing here proved who released it, and the row must say so rather than \
             manufacturing a fact a forensic reader would clear the lane on"
        );

        // One-shot: the same approval cannot release twice. It carries the
        // marker so the request REACHES the consume step — the approver gate
        // runs first now, and a headerless retry would 403 before one-shot was
        // exercised at all, which would leave this cell green while testing
        // nothing about one-shot.
        let (st, _) = send_req(
            &app,
            "POST",
            &format!("/api/email/approve/{apr}"),
            None,
            &[("x-amux-approver", "dashboard")],
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_worker_reply_is_frozen_with_the_threads_resolved_fanout() {
        // The incident's vector: one reply call, recipients the caller never
        // named. The preview must carry the RESOLVED fan-out.
        let home = temp_home();
        let orig = json!({
            "id": "g1", "threadId": "T1",
            "payload": { "headers": [
                { "name": "Message-ID", "value": "<deal@adsk>" },
                { "name": "Subject", "value": "Rollout" },
                { "name": "From", "value": "pat.lee@example.com" },
                { "name": "To", "value": format!("{ACCT}, sam.ortiz@example.com") },
            ]},
        });
        let http = MockHttp::new(vec![
            (
                "GET",
                "q=rfc822msgid",
                200,
                json!({ "messages": [{ "id": "g1" }] }),
            ),
            ("GET", "/messages/g1", 200, orig),
            (
                "POST",
                "/messages/send",
                200,
                json!({ "id": "leak", "threadId": "T1" }),
            ),
        ]);
        let (app, _d, _r) = app_with(http.clone(), home.path());
        let (st, res) = send_req(
            &app,
            "POST",
            "/api/email/reply",
            Some(json!({ "message_id": "<deal@adsk>", "body": "sounds good",
                         "from": ACCT, "reply_all": true })),
            &[("x-amux-worker", "proseware")],
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{res}");
        assert_eq!(res["code"], json!("approval_required"));
        let ext = res["preview"]["external_recipients"].as_array().unwrap();
        assert_eq!(
            ext.len(),
            2,
            "both thread participants the caller never named: {ext:?}"
        );
        assert!(
            http.calls
                .lock()
                .unwrap()
                .iter()
                .all(|(m, u, _)| !(m == "POST" && u.contains("/send"))),
            "the reply must be held, not sent"
        );
    }

    // gtm-engine, 2026-12-02: the sent-mail guard refused a reply to a prospect
    // who had written back after our last send. Driven through the reply route.
    async fn reply_after(inbound_h_ago: f64) -> (StatusCode, Value) {
        let home = temp_home();
        let ts = (chrono::Utc::now() - chrono::Duration::hours(5)).to_rfc3339();
        let p = crate::integrations::email::email_log_path(home.path());
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, format!("{}\n", json!({"ts": ts, "endpoint": "reply", "via": "gmail",
            "to": "ann@prospect.com", "subject": "Re: Pilot", "session": "gtm"}))).unwrap();
        let inbound_ms = chrono::Utc::now().timestamp_millis() - (inbound_h_ago * 3_600_000.0) as i64;
        let orig = json!({
            "id": "g1", "threadId": "T1", "internalDate": inbound_ms.to_string(),
            "payload": { "headers": [
                { "name": "Message-ID", "value": "<ann@prospect>" },
                { "name": "Subject", "value": "Re: Pilot" },
                { "name": "From", "value": "Ann <ann@prospect.com>" },
                { "name": "To", "value": ACCT },
            ]},
        });
        // Each scripted answer is used once: the fan-out lookup, then the
        // guard's lookup of the message being answered.
        let http = MockHttp::new(vec![
            ("GET", "q=rfc822msgid", 200, json!({ "messages": [{ "id": "g1" }] })),
            ("GET", "/messages/g1", 200, orig.clone()),
            ("GET", "q=rfc822msgid", 200, json!({ "messages": [{ "id": "g1" }] })),
            ("GET", "/messages/g1", 200, orig),
            ("POST", "/messages/send", 200, json!({ "id": "leak", "threadId": "T1" })),
        ]);
        let (app, _d, _r) = app_with(http, home.path());
        send_req(&app, "POST", "/api/email/reply",
            Some(json!({ "message_id": "<ann@prospect>", "body": "Happy to, Thursday works.", "from": ACCT })),
            &[("x-amux-worker", "gtm")]).await
    }

    #[tokio::test]
    async fn a_reply_to_a_newer_inbound_is_held_for_approval_not_refused() {
        let (st, res) = reply_after(2.0).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{res}");
        assert_eq!(res["code"], json!("approval_required"), "she wrote after our send: {res}");
    }

    #[tokio::test]
    async fn a_reply_to_the_inbound_we_already_answered_is_still_refused() {
        let (st, res) = reply_after(9.0).await;
        assert_eq!(res["code"], json!("email_already_sent"), "{st} {res}");
    }
}

/// AMUX-4833: a Gmail quota refusal is 429, not 502.
#[cfg(test)]
mod rate_limit_status_tests {
    use super::*;

    /// The VERBATIM body from the filed card, trimmed only of the parts the
    /// detector truncated. Using the real shape is the point: a fixture I
    /// invented would have agreed with whatever predicate I wrote.
    fn real_429_body() -> String {
        r#"gmail api 403: {"error":{"code":403,"details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","domain":"googleapis.com","metadata":{"consumer":"projects/492989726165","quota_limit":"defaultPerMinutePerUser","quota_limit_value":"15000","quota_metric":"gmail.googleapis.com/default"},"reason":"RATE_LIMIT_EXCEEDED"}],"errors":[{"domain":"usageLimits","message":"Quota exceeded for quota metric 'Queries'"}]}}"#.to_string()
    }

    #[tokio::test]
    async fn a_quota_refusal_answers_429_with_retry_after() {
        let r = email_err(&real_429_body());
        assert_eq!(
            r.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "a per-minute quota is upstream DECLINING; 502 says amux is broken and tells the \
             5xx detector the same thing"
        );
        assert_eq!(
            r.headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("60"),
            "the exceeded quota is per MINUTE, so the window turns over within 60s"
        );
        let body = axum::body::to_bytes(r.into_body(), 8192).await.unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["rate_limited"], true);
    }

    /// The control that keeps this from swallowing real faults. An ordinary
    /// upstream failure must STAY a 502, including one whose text merely
    /// mentions a quota — which is why the predicate reads structure rather
    /// than searching for a substring.
    #[tokio::test]
    async fn ordinary_upstream_faults_stay_502() {
        for e in [
            "gmail api 500: {\"error\":{\"code\":500,\"message\":\"Backend Error\"}}",
            "gmail api 404: {\"error\":{\"code\":404,\"message\":\"Not Found\"}}",
            // Mentions the words, carries none of the structure.
            "gmail api 500: {\"error\":{\"code\":500,\"message\":\"usageLimits RATE_LIMIT_EXCEEDED happened downstream\"}}",
            "gmail batch transport error - falling back to single fetches",
        ] {
            assert_eq!(
                email_err(e).status(),
                StatusCode::BAD_GATEWAY,
                "this is amux failing, not declining: {e}"
            );
        }
    }

    /// A dead credential must keep its own 403 + needs_auth answer (AMUX-3809).
    /// The new arm runs in the same function and must not shadow it.
    #[tokio::test]
    async fn a_revoked_token_still_answers_403_needs_auth() {
        let e = "token refresh failed (400): {\"error\":\"invalid_grant\",\"error_description\":\"Token has been expired or revoked\"}";
        let r = email_err(e);
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(r.into_body(), 8192).await.unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["needs_auth"], true, "re-consent, not a retry");
    }
}

#[cfg(test)]
mod resolved_envelope_tests {
    use super::resolved_envelope;
    use serde_json::{json, Value};

    /// The REPLY shape, which is the bug. The frozen payload has no recipient
    /// or subject; reply_send resolved them and returned them on `res`.
    #[test]
    fn an_approved_reply_takes_the_recipient_the_send_resolved() {
        let res = json!({"to": "ilrick@example.com", "subject": "Re: demo", "id": "abc"});
        assert_eq!(
            resolved_envelope(&res, "to", ""),
            json!("ilrick@example.com")
        );
        assert_eq!(resolved_envelope(&res, "subject", ""), json!("Re: demo"));
    }

    /// The SEND shape, and the control for the above: `res` carries no
    /// envelope, the payload does, and the payload must still be used. A fix
    /// that only ever read `res` would pass the reply test and silently blank
    /// every approved SEND row instead — the same defect, moved.
    #[test]
    fn an_approved_send_still_falls_back_to_the_frozen_payload() {
        let res = json!({"id": "abc", "thread_id": "t"});
        assert_eq!(resolved_envelope(&res, "to", "a@b.com"), json!("a@b.com"));
        assert_eq!(resolved_envelope(&res, "subject", "Hello"), json!("Hello"));
    }

    /// An EMPTY string on `res` is not an answer. Treating it as one is how the
    /// original bug read: `unwrap_or("")` made "absent" and "recorded as empty"
    /// the same value.
    #[test]
    fn an_empty_resolved_value_falls_through_instead_of_winning() {
        let res = json!({"to": "", "subject": "   "});
        assert_eq!(resolved_envelope(&res, "to", "a@b.com"), json!("a@b.com"));
        assert_eq!(resolved_envelope(&res, "subject", "Hello"), json!("Hello"));
    }

    /// Neither source has it: null, NOT "". An empty string is a legitimate
    /// header value, so it reads as "there was no recipient" rather than "we
    /// failed to record one", which is the distinction this whole card is about.
    #[test]
    fn nothing_anywhere_records_null_rather_than_an_empty_string() {
        let res = json!({"id": "abc"});
        assert_eq!(resolved_envelope(&res, "to", ""), Value::Null);
        assert_eq!(resolved_envelope(&res, "cc", "  "), Value::Null);
    }

    /// A null on `res` must not beat a real payload value.
    #[test]
    fn an_explicit_null_on_the_result_does_not_beat_the_payload() {
        let res = json!({"cc": Value::Null});
        assert_eq!(resolved_envelope(&res, "cc", "c@d.com"), json!("c@d.com"));
    }
}
