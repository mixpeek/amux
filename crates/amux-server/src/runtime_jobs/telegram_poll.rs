//! Telegram bot long-poll loop.
//!
//! Telegram gives two ways to receive updates: a public webhook (needs a
//! reachable HTTPS endpoint — this box is a Docker container behind a
//! Proxmox NAT with no public IP, so that's out) or `getUpdates` long-polling
//! (works from anywhere with outbound HTTPS, which this box already has for
//! every other connector). MVP takes the polling path; a webhook mode can be
//! added later behind whatever tunnel/reverse-proxy setup exists then — the
//! `telegram_poll_state` checkpoint and the chat links underneath (the
//! bridge's `bridge_links`, read through `db::telegram`) don't change either
//! way.
//!
//! # Message flow
//!
//! - `/link <session>` from a chat that has never linked: validate the
//!   session exists (`session_verbs::all_lane_names`), save the bridge link
//!   (`bridge::save_link`), confirm. Re-linking (chat already mapped) just repoints it — no
//!   separate unlink-then-link dance for the common "I meant a different
//!   session" case.
//! - Any other text from a LINKED chat: posted in the linked worker's thread
//!   through the bridge (`bridge::deliver_to_worker`), which delivers it, and
//!   sends the worker's answer back to the chat.
//! - Any other text from an UNLINKED chat: a one-line nudge back to
//!   `/link <session>`, never silently dropped (ethos rule 3: the honest
//!   refusal beats the quiet nothing) — UNLESS the chat is a group, in which
//!   case it stays silent (see below).
//!
//! # Groups
//!
//! Telegram hands a `chat_id` to a group exactly like a private chat, so the
//! flow above technically already worked for one — with no gate and no
//! filtering, meaning `/link` in an arbitrary group would forward every
//! message from every member. Two rules on top, both group-only:
//!
//! - `/link` in a group only succeeds if the target session ALREADY has a
//!   private link (`db::telegram::has_private_link`) — proves whoever links
//!   the group already controls a private line to that session first.
//! - Once linked, only a message that `@session-name`-mentions a known lane
//!   is delivered; every other message in the group (an unlinked group's
//!   messages too) is silently ignored — no reply, no nudge. A group's
//!   ordinary chatter between humans is not a mistake to correct, and an
//!   unlinked-nudge reply would also advertise the chat_id's reachability to
//!   the whole group before the eligibility gate is even relevant.
//!
//! # Outbound (session -> Telegram)
//!
//! The bridge's outbound loop sends each post in the linked worker's thread
//! back to the chat. `POST /api/telegram/send` (api/telegram.rs) is the
//! explicit send a session or a hook makes on its own.

use super::registry;
use crate::api::session_verbs;
use crate::api::AppState;
use crate::db::telegram as tg_db;
use serde_json::Value;
use crate::integrations::email::{HttpTransport, ReqwestTransport};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const JOB: &str = registry::ids::TELEGRAM_POLL;

/// Long-poll timeout: balance responsiveness (< 1 min for work messages)
/// vs. resource efficiency (fewer polls = less battery/bandwidth).
/// Telegram's max recommended is 30s; we use 45s to reduce polling by ~45%
/// while staying responsive for real-time work interaction.
/// The HTTP client timeout below must exceed this or every poll looks like a network failure.
const POLL_TIMEOUT_SECS: u64 = 45;
/// A connector without a token is healthy-but-idle. Its registry cadence must
/// match this sleep or the shared scheduler-health predicate reports a stall
/// before the loop is supposed to wake.
const NO_TOKEN_SLEEP_SECS: u64 = 5;

fn poll_cadence(token_present: bool) -> Duration {
    Duration::from_secs(if token_present {
        POLL_TIMEOUT_SECS
    } else {
        NO_TOKEN_SLEEP_SECS
    })
}

pub(crate) fn bot_token() -> Option<String> {
    // Credentials are saved live through the Connectors tab; reading only the
    // startup environment made a passing Test leave send/poll unconfigured.
    crate::config::parse_env_file(&crate::config::amux_home().join("server.env"))
        .get("TELEGRAM_BOT_TOKEN")
        .cloned()
        .or_else(|| std::env::var("TELEGRAM_BOT_TOKEN").ok())
        .filter(|s| !s.trim().is_empty())
}

fn api_base(token: &str) -> String {
    // AMUX_BRIDGE_TELEGRAM_BASE points the bot at a stand-in (the bridge e2e),
    // the same knob every chat bridge adapter has.
    let base = crate::config::parse_env_file(&crate::config::amux_home().join("server.env"))
        .get("AMUX_BRIDGE_TELEGRAM_BASE").cloned()
        .or_else(|| std::env::var("AMUX_BRIDGE_TELEGRAM_BASE").ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://api.telegram.org".into());
    format!("{}/bot{token}", base.trim_end_matches('/'))
}

// ---------------------------------------------------------------------------
// Last-report state for `GET /api/telegram/status` — same shape as the other
// jobs' debug surfaces (registry.rs's module doc: read the job's own report,
// never a second copy of the same fact).
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Report {
    pub last_poll_at: Option<f64>,
    pub last_error: Option<String>,
    pub messages_routed: u64,
    pub messages_unlinked: u64,
    /// Messages in a linked GROUP chat that were silently ignored because
    /// they did not @mention a known lane (migration 0054). Silent to the
    /// sender is the point — a group's ordinary chatter must not bounce a
    /// reply — but silent to a sweep would be exactly the failure mode
    /// AF-38/the two-fix rule exists to prevent, so it counts here instead.
    pub messages_group_ignored: u64,
}

static REPORT: OnceLock<Mutex<Report>> = OnceLock::new();

fn report_slot() -> &'static Mutex<Report> {
    REPORT.get_or_init(|| Mutex::new(Report::default()))
}

pub fn last_report() -> Report {
    report_slot()
        .lock()
        .expect("telegram report lock poisoned")
        .clone()
}

fn record_poll(err: Option<String>) {
    let mut r = report_slot().lock().expect("telegram report lock poisoned");
    r.last_poll_at = Some(registry::unix_now());
    r.last_error = err;
}

fn record_routed() {
    report_slot()
        .lock()
        .expect("telegram report lock poisoned")
        .messages_routed += 1;
}

fn record_unlinked() {
    report_slot()
        .lock()
        .expect("telegram report lock poisoned")
        .messages_unlinked += 1;
}

fn record_group_ignored() {
    report_slot()
        .lock()
        .expect("telegram report lock poisoned")
        .messages_group_ignored += 1;
}

/// The loop. Never returns — matches every other `spawn_loop` job (gcal-sync,
/// event-processors, ...). Errors are caught and logged PER TICK, not
/// propagated, so one bad response from Telegram's API doesn't kill the loop
/// for the rest of the process lifetime.
pub async fn run(state: AppState) {
    let client = ReqwestTransport::with_timeout(Duration::from_secs(POLL_TIMEOUT_SECS + 10));

    let mut warned_no_token = false;
    loop {
        let token = bot_token();
        registry::tick_every(JOB, poll_cadence(token.is_some()));
        let Some(token) = token else {
            if !warned_no_token {
                tracing::info!(
                    "telegram_poll: TELEGRAM_BOT_TOKEN not set — idling until a token is pasted \
                     into the connector; saved credentials are checked every 5s"
                );
                warned_no_token = true;
            }
            tokio::time::sleep(Duration::from_secs(NO_TOKEN_SLEEP_SECS)).await;
            continue;
        };
        if warned_no_token {
            tracing::info!(verdict="telegram_saved_credential_observed","saved Telegram credential found; polling resumed without restart");
        }
        warned_no_token = false;

        match poll_once(&client, &token, &state).await {
            Ok(()) => record_poll(None),
            Err(e) => {
                tracing::warn!("telegram_poll: {e}");
                record_poll(Some(e));
                // Back off past Telegram's own long-poll window so a
                // persistent failure (bad token, network down) doesn't spin
                // hot — same shape as gcal-sync's per-account catch-and-continue.
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        }
    }
}

/// One normal polling tick, with its provider network boundary supplied by the caller.
pub async fn poll_once(
    client: &dyn HttpTransport,
    token: &str,
    state: &AppState,
) -> Result<(), String> {
    let offset = {
        let conn = state.store.read().map_err(|e| e.to_string())?;
        tg_db::last_update_id(&conn).map_err(|e| e.to_string())?
    };
    let url = format!(
        "{}/getUpdates?offset={}&timeout={}",
        api_base(token),
        offset + 1,
        POLL_TIMEOUT_SECS
    );
    let (status, body) = client
        .get(&url, None)
        .await
        .map_err(|_| "getUpdates transport failed".to_string())?;
    if !(200..300).contains(&status) || body.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(format!("getUpdates rejected (HTTP {status})"));
    }
    let updates = body
        .get("result")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut max_update_id = offset;
    for update in &updates {
        if let Some(id) = update.get("update_id").and_then(Value::as_i64) {
            max_update_id = max_update_id.max(id);
        }
        handle_update(client, state, update).await;
    }
    if max_update_id > offset {
        state
            .store
            .write_async(move |conn| {
                tg_db::set_last_update_id(conn, max_update_id)?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

async fn handle_update(client: &dyn HttpTransport, state: &AppState, update: &Value) {
    let Some(msg) = update.get("message") else {
        return;
    };
    let Some(chat_id) = msg
        .get("chat")
        .and_then(|c| c.get("id"))
        .and_then(Value::as_i64)
    else {
        return;
    };
    // "private" | "group" | "supergroup" | "channel" — Telegram sends this on
    // every message, so there is never a moment where the type is unknown.
    // Default "private" only covers a malformed/missing field, never a real
    // group (which always carries its own type), so it cannot be used to
    // sneak a group past the eligibility gate below.
    let chat_type = msg
        .get("chat")
        .and_then(|c| c.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("private");
    let is_group = chat_type == "group" || chat_type == "supergroup";
    let text = msg
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return;
    }

    if let Some(session) = text.strip_prefix("/link ").map(str::trim) {
        // Linking gives a chat a line into a worker. Once the owner's Telegram
        // id is listed (AMUX_BRIDGE_OWNERS=telegram:<id>), only the owner can.
        let sender = msg.get("from").and_then(|f| f.get("id")).and_then(Value::as_i64).map(|i| i.to_string()).unwrap_or_default();
        let owners_listed = crate::config::parse_env_file(&crate::config::amux_home().join("server.env"))
            .get("AMUX_BRIDGE_OWNERS").cloned().or_else(|| std::env::var("AMUX_BRIDGE_OWNERS").ok())
            .is_some_and(|v| v.contains("telegram:"));
        if owners_listed && !crate::bridge::is_owner("telegram", &sender) {
            tracing::warn!(chat_id, sender, verdict = "telegram_link_refused_not_owner", measured = true, n_considered = 1,
                "telegram_poll: someone other than the owner tried to /link a chat");
            if !is_group {
                send_reply(client, chat_id, "Only the owner of this amux can link a chat.").await;
            }
            return;
        }
        if !owners_listed {
            tracing::warn!(chat_id, sender, verdict = "telegram_link_unverified_owner", measured = true, n_considered = 1,
                "telegram_poll: a chat was linked with no owner id listed, so anyone who finds the bot can do this; set AMUX_BRIDGE_OWNERS=telegram:<your id>");
        }
        link_chat(client, state, chat_id, session, chat_type).await;
        return;
    }

    let link = {
        let Ok(conn) = state.store.read() else { return };
        tg_db::by_chat(&conn, chat_id).ok().flatten()
    };
    let Some(link) = link else {
        // A linked GROUP is common ground (everyone in it can see this), but
        // an UNLINKED group replying "not linked, send /link" to every
        // stray message from every member would be its own noise problem —
        // and worse, it would advertise that this chat_id is reachable at
        // all to anyone in the group, before the eligibility gate below is
        // even relevant. Stay silent in an unlinked group; the private-chat
        // nudge is unchanged (a 1:1 chat has exactly one person to nudge).
        if is_group {
            record_group_ignored();
            return;
        }
        record_unlinked();
        send_reply(
            client,
            chat_id,
            "Not linked to any amux session yet. Send `/link <session-name>` first.",
        )
        .await;
        return;
    };

    // Check for @lane mention at start of message: "@session_name remaining text"
    // If present, route to that lane; otherwise use the mapped session.
    let (target_session, message_text) = if text.starts_with('@') {
        let parts: Vec<&str> = text.splitn(2, ' ').collect();
        let mention = parts[0].trim_start_matches('@');
        let known = session_verbs::all_lane_names();
        if known.iter().any(|n| n == mention) {
            // Valid lane mention found
            let remaining = if parts.len() > 1 { parts[1] } else { "" };
            (mention.to_string(), remaining.to_string())
        } else if link.is_group {
            // A GROUP typo gets no fallback delivery and no reply — unlike
            // the private-chat arm below, guessing "deliver to the default
            // anyway" here means every mistyped @mention from anyone in the
            // group forwards their message to a session they may not have
            // meant to address at all, which is exactly the noise the
            // mention-only rule exists to prevent. Still WARN (sweep-
            // catchable) so a real typo pattern is findable without being a
            // per-message reply in a chat full of humans.
            tracing::warn!(
                "telegram_poll: unknown lane mention '@{}' from GROUP chat {}, message ignored (not forwarded)",
                mention,
                chat_id
            );
            record_group_ignored();
            return;
        } else {
            // Invalid mention: still deliver the whole text to the default
            // session (never silently dropped — ethos rule 3), but a typo'd
            // or unknown lane name was otherwise INVISIBLE — the message
            // lands wherever the /link default happens to be, indistinguishable
            // from a message that never intended to address a lane at all.
            // Found 2026-08-30: `@fronstage ...` (typo for `frontstage`) sat
            // silently in the default session; the sender had no signal that
            // routing missed, so "frontstage doesn't start from Telegram"
            // read as an auto-wake bug when the message never reached
            // send_text for that lane at all. WARN (sweep-catchable) + tell
            // the sender inline, same as the unlinked-chat nudge below.
            tracing::warn!(
                "telegram_poll: unknown lane mention '@{}' from chat {}, falling back to default session '{}'",
                mention,
                chat_id,
                link.session
            );
            let reply = format!(
                "Note: '@{mention}' isn't a known lane — delivered to '{}' instead. Known lanes: {}",
                link.session,
                known.join(", ")
            );
            send_reply(client, chat_id, &reply).await;
            (link.session.clone(), text.to_string())
        }
    } else if link.is_group {
        // GROUP, no @mention at all: a linked group must not forward every
        // message from every member, only ones deliberately addressed to a
        // lane. Silent, not a reply: a group's ordinary chatter is not a
        // mistake to correct.
        record_group_ignored();
        return;
    } else {
        (link.session.clone(), text.to_string())
    };

    // Through the chat bridge (bridge/mod.rs): a durable message with a reply
    // ref, so the worker's answer comes back by the bridge's outbound loop
    // rather than by reading the worker's screen. An @mention moves the
    // chat's answers to that worker and keeps its /link default.
    let mut inbound = crate::bridge::adapters::telegram_parse(update).unwrap_or_default();
    inbound.text = message_text.clone();
    let ok = crate::bridge::deliver_to_worker(state, inbound, &target_session).await;
    let msg = if ok { String::new() } else { format!("'{target_session}' is not a worker amux can deliver to") };
    if ok {
        record_routed();
    } else {
        tracing::warn!(
            "telegram_poll: delivery to session '{}' failed for chat {}: {}",
            target_session,
            chat_id,
            msg
        );
        send_reply(
            client,
            chat_id,
            &format!("Couldn't deliver to '{}': {}", target_session, msg),
        )
        .await;
    }
}

async fn link_chat(
    client: &dyn HttpTransport,
    state: &AppState,
    chat_id: i64,
    session: &str,
    chat_type: &str,
) {
    if session.is_empty() {
        send_reply(client, chat_id, "Usage: /link <session-name>").await;
        return;
    }
    let known = session_verbs::all_lane_names();
    if !known.iter().any(|n| n == session) {
        send_reply(
            client,
            chat_id,
            &format!(
                "No such session '{session}'. Known sessions: {}",
                known.join(", ")
            ),
        )
        .await;
        return;
    }
    let is_group = chat_type == "group" || chat_type == "supergroup";
    if is_group {
        // Eligibility gate (owner, 2026-09-02): a group may only link to a
        // session that already has a private link — proves whoever is
        // linking the group already controls a private line to that
        // session, before it becomes reachable from everyone else in the
        // group. Checked here, not just at the API layer, because this is
        // the path an actual Telegram user actually reaches.
        let already_private = match state.store.read() {
            Ok(conn) => tg_db::has_private_link(&conn, session).unwrap_or(false),
            Err(_) => false,
        };
        if !already_private {
            send_reply(
                client,
                chat_id,
                &format!(
                    "'{session}' has no private link yet — message the bot directly and \
                     send `/link {session}` there first, then this group link is allowed."
                ),
            )
            .await;
            return;
        }
    }
    let stored = crate::bridge::save_link(
        state,
        tg_db::PLATFORM,
        &chat_id.to_string(),
        is_group,
        &format!("w:{session}"),
        crate::bridge::TELEGRAM_POLL_LINK,
    )
    .await;
    match stored {
        Ok(_) if is_group => {
            send_reply(
                client,
                chat_id,
                &format!(
                    "Linked. Only messages here that start with @{session} go to it — \
                     everything else in this group is ignored."
                ),
            )
            .await
        }
        Ok(_) => {
            send_reply(
                client,
                chat_id,
                &format!("Linked. Messages here now go to '{session}'."),
            )
            .await
        }
        Err(e) => {
            tracing::warn!("telegram_poll: link write failed for chat {chat_id}: {e}");
            send_reply(client, chat_id, "Internal error linking — try again.").await;
        }
    }
}

/// Fire-and-forget outbound send, used for the bot's own replies (link
/// confirmation, unlinked nudge, delivery-failure notice). Errors are logged,
/// not propagated — a failed reply must never take down the poll loop that's
/// still holding real Telegram updates to process.
async fn send_reply(client: &dyn HttpTransport, chat_id: i64, text: &str) {
    let Some(token) = bot_token() else { return };
    // Plain text, no formatting — these are short fixed status strings
    // ("Linked.", the unlinked nudge), never worth the entity-parsing risk.
    if let Err(e) = send_message_with(client, &token, chat_id, text, None).await {
        tracing::warn!("telegram_poll: reply to chat {chat_id} failed: {e}");
    }
}

/// Strip HTML tags for the plain-text fallback below — not a sanitizer (this
/// text is going TO Telegram, not being embedded in a page we render), just
/// good enough to turn `<b>x</b>` into `x` instead of a user reading raw
/// angle brackets when entity parsing rejected the formatted version. Also
/// unwinds the handful of entities the sender's HTML converter produces
/// (`&amp;`/`&lt;`/`&gt;`/`&quot;`/`&#39;`) — no crate for this, the input is
/// our own converter's output, not arbitrary untrusted HTML.
fn strip_html_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

/// `POST {base}/sendMessage`, through the caller's transport. `pub(crate)` so
/// `api::telegram`'s `POST /api/telegram/send` reuses the exact same call
/// rather than a second HTTP-shape spelling of it (D6).
///
/// `parse_mode: Some("HTML")` lets a caller send Telegram's HTML-subset
/// markup (core.telegram.org/bots/api#formatting-options — bold/italic/
/// strikethrough/code/pre/links/blockquote; no native headings/lists/
/// tables). Telegram REJECTS the whole message on a single malformed
/// entity (an unclosed tag, a bad href) — since the caller's HTML came from
/// a regex-based converter over arbitrary markdown, not a real parser, that
/// is a real failure mode, not a hypothetical one. On that specific
/// rejection this retries ONCE as plain text (tags stripped) rather than
/// dropping the message: a reply with visible `<b>` tags, or no reply at
/// all, is worse than one that lost its formatting but still arrived
/// (ethos rule 3 — the honest degradation, not a silent loss).
pub(crate) async fn send_message_with(
    client: &dyn HttpTransport,
    token: &str,
    chat_id: i64,
    text: &str,
    parse_mode: Option<&str>,
) -> Result<(), String> {
    let mut body = serde_json::json!({ "chat_id": chat_id, "text": text });
    if let Some(mode) = parse_mode {
        body["parse_mode"] = serde_json::Value::String(mode.to_string());
    }
    let url = format!("{}/sendMessage", api_base(token));
    let (status, response) = match client.post_json(&url, None, &body).await {
        Ok(pair) => pair,
        Err(_) => {
            tracing::warn!(
                verdict = "telegram_send_retry",
                "Telegram send transport failed; retrying once"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
            client
                .post_json(&url, None, &body)
                .await
                .map_err(|_| "Telegram send failed after retry".to_string())?
        }
    };
    if (200..300).contains(&status) && response["ok"] == true {
        return Ok(());
    }
    if parse_mode.is_some()
        && status == 400
        && response["description"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .contains("parse entities")
    {
        tracing::warn!(
            verdict = "telegram_format_retry",
            "Telegram rejected formatting; retrying plain text"
        );
        let (status, response) = client
            .post_json(
                &url,
                None,
                &serde_json::json!({"chat_id":chat_id,"text":strip_html_tags(text)}),
            )
            .await
            .map_err(|_| "Telegram plain-text retry failed".to_string())?;
        if (200..300).contains(&status) && response["ok"] == true {
            return Ok(());
        }
    }
    tracing::warn!(
        http_status = status,
        verdict = "telegram_send_rejected",
        "Telegram rejected outbound message"
    );
    Err(format!("Telegram send rejected (HTTP {status})"))
}

/// Build a `multipart/form-data` body by hand. Avoids enabling reqwest's
/// `multipart` feature (a Cargo.lock change) for one caller.
fn multipart_body(
    boundary: &str,
    fields: &[(&str, &str)],
    file_field: &str,
    filename: &str,
    bytes: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 512);
    for (k, v) in fields {
        out.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                .as_bytes(),
        );
    }
    out.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{file_field}\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    out.extend_from_slice(bytes);
    out.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    out
}

/// Send a file to a chat: `sendPhoto` when `as_photo`, else `sendDocument`.
/// No retry (a retried upload could double-deliver); failures are returned
/// and the caller logs them.
pub(crate) async fn send_file(
    token: &str,
    chat_id: i64,
    filename: &str,
    bytes: &[u8],
    caption: Option<&str>,
    as_photo: bool,
) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| format!("building telegram http client: {e}"))?;
    let (method, field) = if as_photo {
        ("sendPhoto", "photo")
    } else {
        ("sendDocument", "document")
    };
    // Filenames come from a path on this box; keep only safe characters so the
    // header cannot be broken out of.
    let safe_name: String = filename
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect();
    let chat = chat_id.to_string();
    let mut fields = vec![("chat_id", chat.as_str())];
    if let Some(c) = caption {
        fields.push(("caption", c));
    }
    let boundary = format!("amuxb{:016x}", rand_u64());
    let body = multipart_body(&boundary, &fields, field, &safe_name, bytes);
    let resp = client
        .post(format!("{}/{method}", api_base(token)))
        .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
        .body(body)
        .send()
        .await
        .map_err(|e| format!("{method} request: {e}"))?;
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    let err_body = resp.text().await.unwrap_or_default();
    Err(format!("{method} rejected (status {status}): {err_body}"))
}

fn rand_u64() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    // Register the conservative idle cadence first. If a token exists the
    // loop's first `tick_every` tightens this to the long-poll interval. This
    // also stays correct if the spawned task reaches its first tick before
    // `spawn_loop` has inserted the registry row.
    registry::spawn_loop(JOB, Some(poll_cadence(false)), move || run(state.clone()))
}

#[cfg(test)]
mod cadence_tests {
    use super::*;

    #[test]
    fn registry_cadence_matches_configured_and_idle_loops() {
        assert_eq!(poll_cadence(true), Duration::from_secs(POLL_TIMEOUT_SECS));
        assert_eq!(
            poll_cadence(false),
            Duration::from_secs(NO_TOKEN_SLEEP_SECS)
        );
        assert!(
            poll_cadence(false) <= Duration::from_secs(5),
            "saved credentials must be discovered within five seconds without restart"
        );
    }
}
