//! Every direct outbound message waits for the owner, with its full context.
//!
//! THE OWNER'S RULE (2026-11-25): "all direct outbound comms (slack, email,
//! twitter response/dm, linkedin comment/dm, etc.) should go thru the amux
//! approval flow", and the approval should be "rich enough for full context".
//! Email (email_approval.rs), chat-bridge posts (bridge/mod.rs), phone calls
//! (calls.rs) and social posts (social_publish.rs) hold through their own
//! records. This module holds the rest: a message a worker sends by driving a
//! site in the browser (an X reply or DM, a LinkedIn comment or DM, a Reddit
//! or HN comment), which the server cannot send itself.
//!
//! THE FLOW. The worker files `POST /api/outbound` with the exact text, where
//! it goes, and why. It becomes a held row here and one Needs-you approval
//! card (approval_cards, kind `outbound`). Approving it opens a window
//! (`AMUX_OUTBOUND_WINDOW_S`, default 30 min) in which that worker's amux
//! browser may type on that site, and tells the worker to go ahead. The
//! worker then reports `POST /api/outbound/<id>/done` with the posted URL.
//! Outside a window, the browser refuses a worker's typing on an outbound site
//! (`outbound_needs_approval`), so the hold is enforced where the send happens.
//! An approved CRM touch (crm_agent approve_touch) opens the same window for
//! its target, because the owner already saw that exact message there. A
//! touch approved by its sequence's approval (api/crm_seq_approval.rs) opens
//! it too, and its worker renews it when it starts the send.
//!
//! FULL CONTEXT. Every hold, here and in the other kinds, carries one context
//! object (see [`context`]): channel, action, account, recipient, target, the
//! full text, the worker's reason, the message being answered and the recent
//! thread. The card's description renders it ([`context_desc`]) and the
//! Needs-you item carries it whole (`outbound`), so the owner decides from
//! the same facts the worker had.

use amux_core::revision::MutationKind;

use axum::extract::{Path as AxPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

use super::AppState;

/// Sites whose compose boxes send a message to someone outside. A host
/// matches itself and its subdomains; twitter.com is x.com.
pub const HOSTS: &[&str] = &[
    "x.com",
    "linkedin.com",
    "reddit.com",
    "news.ycombinator.com",
    "facebook.com",
    "messenger.com",
    "instagram.com",
    "threads.net",
    "bsky.app",
    "discord.com",
    "app.slack.com",
    "web.whatsapp.com",
    "web.telegram.org",
    "producthunt.com",
    "indiehackers.com",
    "dev.to",
    "medium.com",
];

const WINDOW_ENV: &str = "AMUX_OUTBOUND_WINDOW_S";

/// Channels the server sends itself once the owner approves: no worker types
/// anything, so the owner may also edit the text and schedule the send, as
/// with email (owner, 2026-12-05: "run thru same outbound flow ... all the
/// same primitives we allow like scheduling"). runtime_jobs/outbound_sender.rs
/// sends them.
pub fn server_sends(channel: &str) -> bool {
    matches!(channel, "whatsapp" | "imessage" | "sms")
}
const MAX_TEXT: usize = 40_000;

fn now() -> i64 {
    crate::config::now_f64() as i64
}

pub(crate) fn window_s() -> i64 {
    std::env::var(WINDOW_ENV).ok().and_then(|v| v.trim().parse().ok()).filter(|v: &i64| *v > 0).unwrap_or(1800)
}

/// The host of `url`, lowercased, without `www.`.
pub fn host_of(url: &str) -> Option<String> {
    let rest = url.trim().split_once("://").map(|(_, r)| r).unwrap_or(url.trim());
    let host = rest.split(['/', '?', '#']).next()?.rsplit('@').next()?.split(':').next()?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    (!host.is_empty()).then_some(host)
}

/// The outbound site `url` is on, if any (`twitter.com` reads as `x.com`).
/// A Slack workspace host (`mixpeek.slack.com`, what a permalink names) reads
/// as `app.slack.com`, the client that posts: they are one surface. Before this
/// an approval filed with a permalink was keyed `mixpeek.slack.com`, typing in
/// the signed-in client asked for `app.slack.com`, and OUT-44 (approved) could
/// not be posted (mxp-presales, 2026-12-23). Typing on the workspace host was
/// not gated at all.
pub fn outbound_host(url: &str) -> Option<&'static str> {
    let h = host_of(url)?;
    let h = if h == "twitter.com" || h.ends_with(".twitter.com") { "x.com".to_string() } else { h };
    let h = if slack_workspace_host(&h) { "app.slack.com".to_string() } else { h };
    HOSTS.iter().copied().find(|s| h == *s || h.ends_with(&format!(".{s}")))
}

/// `<workspace>.slack.com` (one label before `slack.com`), not Slack's own
/// marketing, docs or status sites.
fn slack_workspace_host(h: &str) -> bool {
    h.strip_suffix(".slack.com")
        .is_some_and(|ws| !ws.is_empty() && !ws.contains('.') && !matches!(ws, "api" | "status" | "docs" | "slackhq" | "get"))
}

/// The window key for a channel addressed by recipient rather than URL (a
/// Telegram chat id): `telegram:<chat_id>`.
pub fn recipient_key(channel: &str, to: &str) -> String {
    format!("{}:{}", channel.trim().to_ascii_lowercase(), to.trim())
}

pub fn id_label(n: i64) -> String {
    format!("OUT-{n}")
}

pub(crate) fn parse_id(s: &str) -> Option<i64> {
    s.trim().trim_start_matches("OUT-").trim_start_matches("out-").parse().ok()
}

fn bad(code: StatusCode, err: &str, msg: String) -> Response {
    (code, Json(json!({"ok": false, "code": err, "error": msg}))).into_response()
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

// ── The shared context object ──────────────────────────────────────────────

/// What a worker may say about a send beyond the send itself: `reason` (or
/// `why`), and `context` {parent: {author, text, url, ts}, thread: [{author,
/// text, ts}], contact, notes, links}. Text is bounded, so a card stays
/// readable. Other keys are not stored; [`unknown_fields`] tells the worker.
pub fn caller_context(body: &Value) -> Value {
    let s = |v: &Value, k: &str, n: usize| v.get(k).and_then(Value::as_str).map(|t| clip(t.trim(), n)).unwrap_or_default();
    let reason = [s(body, "reason", 2000), s(body, "why", 2000)].into_iter().find(|t| !t.is_empty()).unwrap_or_default();
    let c = body.get("context").cloned().unwrap_or(Value::Null);
    let mut out = json!({"reason": reason});
    if let Some(p) = c.get("parent").filter(|p| p.is_object()) {
        out["parent"] = json!({"author": s(p, "author", 200), "text": s(p, "text", 8000), "url": s(p, "url", 500), "ts": s(p, "ts", 60)});
    }
    if let Some(t) = c.get("thread").and_then(Value::as_array) {
        out["thread"] = Value::Array(
            t.iter().rev().take(12).rev()
                .map(|m| json!({"author": s(m, "author", 200), "text": s(m, "text", 2000), "ts": s(m, "ts", 60)}))
                .collect(),
        );
    }
    for k in ["contact", "notes", "source"] {
        if let Some(v) = c.get(k).and_then(Value::as_str).filter(|v| !v.trim().is_empty()) {
            out[k] = json!(clip(v.trim(), 2000));
        }
    }
    if let Some(l) = c.get("links").and_then(Value::as_array) {
        out["links"] = json!(l.iter().filter_map(Value::as_str).take(20).map(|u| clip(u, 500)).collect::<Vec<_>>());
    }
    out
}

/// The fields a request was sent that nothing here reads. A worker that sent
/// files under a name the server did not know heard "ok" and the owner saw no
/// files (OUT-42, 2026-12-21), so the reply names what was not kept.
fn unknown_fields(b: &Value) -> Vec<String> {
    const TOP: &[&str] = &["channel", "action", "account", "to", "target_url", "text", "body", "reason", "why", "context",
        "crm_touch", "resend_reason", "send_at", "attachments"];
    const CTX: &[&str] = &["parent", "thread", "contact", "notes", "source", "links"];
    let keys = |v: &Value, known: &[&str], pre: &str| {
        v.as_object().map(|o| o.keys().filter(|k| !known.contains(&k.as_str())).map(|k| format!("{pre}{}", clip(k, 60))).collect::<Vec<_>>()).unwrap_or_default()
    };
    let mut out = keys(b, TOP, "");
    out.extend(keys(&b["context"], CTX, "context."));
    out.truncate(20);
    out
}

/// One context object for a held send of any kind. `extra` is
/// [`caller_context`] or the kind's own facts (a reply's parent message).
#[allow(clippy::too_many_arguments)]
pub fn context(channel: &str, action: &str, account: &str, to: &str, target: &str, subject: &str, text: &str,
    worker: &str, extra: &Value) -> Value {
    let mut c = json!({
        "channel": channel, "action": action, "account": account, "to": to, "target_url": target,
        "subject": subject, "text": text, "worker": worker,
    });
    if let Some(o) = extra.as_object() {
        for (k, v) in o {
            if !(v.is_null() || v.as_str() == Some("") || v.as_array().is_some_and(|a| a.is_empty())) {
                c[k] = v.clone();
            }
        }
    }
    c
}

/// The context as card text: what goes where, why, what it answers, the
/// recent thread, and the full text last.
pub fn context_desc(c: &Value) -> String {
    let s = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let mut out = Vec::new();
    let what = [s("channel"), s("action")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" ");
    if !what.is_empty() {
        out.push(format!("What: {what}{}", if s("account").is_empty() { String::new() } else { format!(", as {}", s("account")) }));
    }
    for (k, label) in [("to", "To"), ("target_url", "Where"), ("subject", "Subject"), ("worker", "Asked by"), ("contact", "Contact")] {
        if !s(k).is_empty() {
            out.push(format!("{label}: {}", s(k)));
        }
    }
    out.push(format!("Why: {}", if s("reason").is_empty() { "the worker gave no reason".into() } else { s("reason") }));
    if let Some(p) = c.get("parent").filter(|p| p.is_object()) {
        let ps = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let who = [ps("author"), ps("ts")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", ");
        out.push(format!("\nReplying to{}:", if who.is_empty() { String::new() } else { format!(" ({who})") }));
        if !ps("url").is_empty() {
            out.push(ps("url"));
        }
        let text = ps("text");
        if text.is_empty() {
            out.push(format!("(not shown: {})", p.get("why_unmeasured").and_then(Value::as_str).unwrap_or("no text was given")));
        } else {
            out.extend(clip(&text, 4000).lines().map(|l| format!("> {l}")));
        }
    }
    if let Some(t) = c.get("thread").and_then(Value::as_array).filter(|t| !t.is_empty()) {
        out.push("\nRecent conversation:".into());
        for m in t {
            let ms = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
            out.push(format!("- {}: {}", if ms("author").is_empty() { "?".into() } else { ms("author") }, clip(&ms("text").replace('\n', " "), 400)));
        }
    }
    if !s("notes").is_empty() {
        out.push(format!("\nNotes: {}", s("notes")));
    }
    if let Some(l) = c.get("links").and_then(Value::as_array).filter(|l| !l.is_empty()) {
        out.push(format!("Links: {}", l.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")));
    }
    let files = super::outbound_files::of(c);
    if !files.is_empty() {
        out.push(format!("\nAttachments ({}):", files.len()));
        out.extend(files.iter().map(|f| format!("- {} ({} bytes)", f["filename"].as_str().unwrap_or("attachment"), f["size"].as_u64().unwrap_or(0))));
    }
    out.push(format!("\nFull text:\n{}", s("text")));
    out.join("\n")
}

// ── Rows ───────────────────────────────────────────────────────────────────

fn row_json(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let ctx: String = r.get(9)?;
    Ok(json!({
        "id": id_label(r.get(0)?), "worker": r.get::<_, String>(1)?, "channel": r.get::<_, String>(2)?,
        "action": r.get::<_, String>(3)?, "account": r.get::<_, String>(4)?, "to": r.get::<_, String>(5)?,
        "target_url": r.get::<_, String>(6)?, "host": r.get::<_, String>(7)?, "text": r.get::<_, String>(8)?,
        "context": serde_json::from_str::<Value>(&ctx).unwrap_or_else(|_| json!({})),
        "crm_touch": r.get::<_, String>(10)?, "state": r.get::<_, String>(11)?, "created_at": r.get::<_, i64>(12)?,
        "decided_at": r.get::<_, Option<i64>>(13)?, "decided_by": r.get::<_, String>(14)?,
        "decision_note": r.get::<_, String>(15)?, "window_until": r.get::<_, Option<i64>>(16)?,
        "done_at": r.get::<_, Option<i64>>(17)?, "result_url": r.get::<_, String>(18)?,
        "send_at": r.get::<_, Option<i64>>(19)?, "draft_body": r.get::<_, String>(20)?, "result_note": r.get::<_, String>(21)?,
    }))
}

const COLS: &str = "id, worker, channel, action, account, recipient, target_url, host, body, context, crm_touch, state, \
    created_at, decided_at, decided_by, decision_note, window_until, done_at, result_url, send_at, draft_body, result_note";

pub fn get_in(conn: &Connection, id: i64) -> rusqlite::Result<Option<Value>> {
    conn.query_row(&format!("SELECT {COLS} FROM outbound_requests WHERE id = ?1"), [id], row_json).optional()
}

/// The approved request (or approved CRM touch) that lets `worker` type on
/// `host` now, as its label: `OUT-<n>` or `touch:<id>`.
pub fn window_in(conn: &Connection, worker: &str, host: &str, at: i64) -> Option<String> {
    let out = conn
        .query_row(
            // An approval stored before Slack workspace hosts read as
            // app.slack.com keeps its raw host (OUT-44: mixpeek.slack.com).
            "SELECT id FROM outbound_requests WHERE worker = ?1 AND state = 'approved'
               AND (host = ?2 OR (?2 = 'app.slack.com' AND host LIKE '%.slack.com'))
               AND COALESCE(window_until, 0) > ?3 ORDER BY id DESC LIMIT 1",
            rusqlite::params![worker, host, at],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .ok()
        .flatten()
        .map(id_label);
    out.or_else(|| {
        // The window runs from the approval, or from when the worker began a
        // touch its approved sequence covers (crm_seq_approval: POST
        // /api/crm/touches/{id}/window), so yesterday's approval is not stale.
        // A touch with no target URL is matched by its channel's site. A
        // paused sequence's touches open nothing.
        let mut st = conn
            .prepare("SELECT t.id, CASE WHEN t.target_url <> '' THEN t.target_url WHEN t.channel = 'linkedin' THEN 'https://www.linkedin.com/'
                        WHEN t.channel = 'x' THEN 'https://x.com/' ELSE '' END FROM crm_touches t WHERE t.assignee = ?1 AND t.status = 'approved'
                        AND t.deleted IS NULL AND MAX(COALESCE(t.approved_at, 0), COALESCE(t.window_opened_at, 0)) > ?2
                        AND NOT EXISTS (SELECT 1 FROM crm_sequences s WHERE s.id = t.sequence AND s.paused_at IS NOT NULL)")
            .ok()?;
        let rows: Vec<(String, String)> = st
            .query_map(rusqlite::params![worker, at - window_s()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .ok()?
            .flatten()
            .collect();
        rows.into_iter().find(|(_, u)| outbound_host(u) == Some(host)).map(|(id, _)| format!("touch:{id}"))
    })
}

// ── The browser gate ───────────────────────────────────────────────────────

/// A site's API methods that only read (lowercased). A POST naming one of
/// these and no send method is not a send.
const SITE_API_READS: &[&str] = &[
    "conversations.history", "conversations.replies", "conversations.info", "conversations.list",
    "conversations.members", "users.conversations", "users.info", "users.list", "search.messages",
    "auth.test", "team.info", "client.counts", "client.boot",
];

/// Whether EVERY fetch in a (lowercased) script targets a literal
/// `.../api/<method>` URL whose method is a read. A fetch whose URL is a
/// variable, another endpoint, or any write method makes it false, so one
/// read method in a script cannot cover a write beside it.
fn fetches_only_reads(lower: &str) -> bool {
    static FETCH: std::sync::OnceLock<Option<regex::Regex>> = std::sync::OnceLock::new();
    // A pattern that cannot build reads every script as a write: fail closed.
    let Some(re) = FETCH.get_or_init(|| regex::Regex::new(r#"fetch\s*\(\s*(['"`])([^'"`]*)['"`]"#).ok()) else {
        return false;
    };
    let calls = lower.matches("fetch(").count() + lower.matches("fetch (").count();
    let urls: Vec<&str> = re.captures_iter(lower).filter_map(|c| c.get(2).map(|m| m.as_str())).collect();
    calls > 0
        && urls.len() == calls
        && urls.iter().all(|u| {
            let path = u.split(['?', '#']).next().unwrap_or("");
            path.rsplit_once("/api/").map(|(_, m)| SITE_API_READS.contains(&m)).unwrap_or(false)
        })
}

/// Whether a browser action puts text into the page: typing, filling, a
/// paste, a file upload, or script that writes into a field or clicks.
pub fn action_writes(action: &str, body: &Value) -> bool {
    match action {
        "type" | "input" | "files" => true,
        // Text for a prompt. Pressing its OK alone is a click, as Enter is.
        "dialog" => body.get("text").and_then(Value::as_str).is_some_and(|t| !t.is_empty()),
        "key" => {
            let k = body.get("key").and_then(Value::as_str).unwrap_or("");
            // A single character is typing by another name.
            if crate::integrations::browser_input::parse_key(k).is_ok_and(|k| k.writes()) {
                return true;
            }
            let k = k.to_ascii_lowercase();
            (k.contains("meta") || k.contains("control") || k.contains("ctrl") || k.contains("cmd")) && k.ends_with('v')
        }
        "eval" => {
            let s = body.get("script").and_then(Value::as_str).unwrap_or("");
            let dom = ["insertText", "execCommand", ".value=", ".value =", "innerText=", "innerText =", "textContent=",
                "textContent =", "innerHTML=", "innerHTML =", "dispatchEvent", ".click(", ".submit(", "DataTransfer"]
                .iter()
                .any(|p| s.contains(p));
            // A script can also send without touching the page: a request to
            // the site's own API with the page's token. On 12-11 a worker
            // posted Slack DMs as the owner through `cdp eval` with a fetch to
            // chat.postMessage, and none of the DOM patterns above matched.
            let lower = s.to_ascii_lowercase();
            let api = ["chat.postmessage", "chat.update", "chat.memessage", "chat.schedulemessage", "files.upload",
                "files.completeuploadexternal", "sendbeacon", "xmlhttprequest", "websocket("]
                .iter()
                .any(|p| lower.contains(p));
            // Slack's web API takes even its reads as a POST form, so a POST
            // that names only read methods is a read (mxp-tailspin, 12-11:
            // it reads a customer's replies with conversations.history).
            let posts = (lower.contains("fetch(") || lower.contains("fetch (")) && lower.contains("post") && !fetches_only_reads(&lower);
            dom || api || posts
        }
        _ => false,
    }
}

/// Pages on an outbound site that set up an account or an app and reach no
/// person: OAuth consent, the account's connected-apps and tester settings,
/// and the developer consoles. Approval is for messages and posts people
/// read (owner, 2026-12-15: "Outbound should be outbound communication like
/// email, slack, DM ... this kind of shit should just be done"). Returns the
/// kind of setup page, or None for every other page, which stays gated.
pub fn setup_page(url: &str) -> Option<&'static str> {
    let host = host_of(url)?;
    let rest = url.trim().split_once("://").map(|(_, r)| r).unwrap_or(url.trim());
    let path = rest.find('/').map(|i| &rest[i..]).unwrap_or("/");
    let path = path.split(['?', '#']).next().unwrap_or("/").to_ascii_lowercase();
    const CONSOLES: &[&str] = &["developers.facebook.com", "developer.x.com", "developer.twitter.com", "developer.linkedin.com", "developers.tiktok.com"];
    if CONSOLES.contains(&host.as_str()) {
        return Some("developer_console");
    }
    let oauth = match host.as_str() {
        "x.com" | "twitter.com" => path.starts_with("/i/oauth2/authorize") || path.starts_with("/oauth/authorize"),
        "instagram.com" => path.starts_with("/oauth/") || path.starts_with("/consent"),
        "linkedin.com" => path.starts_with("/oauth/"),
        "facebook.com" | "m.facebook.com" => path.starts_with("/dialog/oauth") || (path.starts_with("/v") && path.contains("/dialog/oauth")),
        _ => false,
    };
    if oauth {
        return Some("oauth_consent");
    }
    if host == "instagram.com" && path.starts_with("/accounts/manage_access") {
        return Some("connected_apps");
    }
    // Signing an account in reaches nobody either (owner, 2026-12-15: "You
    // should be able to do all 4 yourself").
    let sign_in = match host.as_str() {
        "x.com" | "twitter.com" => path.starts_with("/i/flow/login") || path == "/login" || path.starts_with("/account/access") || path.starts_with("/account/login_challenge"),
        "instagram.com" => path.starts_with("/accounts/login") || path.starts_with("/accounts/password/reset") || path.starts_with("/accounts/onetap") || path.starts_with("/challenge") || path.starts_with("/accounts/emailsignup") || path.starts_with("/_n/"),
        "linkedin.com" => path == "/login" || path.starts_with("/login/") || path.starts_with("/uas/login") || path.starts_with("/checkpoint/"),
        "facebook.com" | "m.facebook.com" | "business.facebook.com" => {
            path == "/login" || path.starts_with("/login/") || path.starts_with("/login.php") || path.starts_with("/checkpoint/")
                || path.starts_with("/recover/") || path.starts_with("/two_step_verification/") || path.starts_with("/business/loginpage")
        }
        _ => false,
    };
    if sign_in {
        return Some("sign_in");
    }
    None
}

/// The refusal for a worker's write into an outbound site with no approved
/// request open, or `None` to let it through. `server_drive` is the server's
/// own publisher (it holds its own approval: social_publish).
pub fn browser_gate(state: &AppState, worker: &str, page_url: &str, action: &str, body: &Value) -> Option<Response> {
    if worker.trim().is_empty() || !action_writes(action, body) {
        return None;
    }
    let host = outbound_host(page_url)?;
    if let Some(kind) = setup_page(page_url) {
        tracing::info!(worker, host, action, kind, url = %clip(page_url, 200), measured = true, n_considered = 1,
            verdict = "outbound_browser_setup_page", "outbound: a setup page on an outbound site reaches nobody, so it needs no approval");
        return None;
    }
    if let Some(refused) = files_gate(state, worker, host) {
        return Some(refused);
    }
    let open = state.store.read().ok().and_then(|c| window_in(&c, worker, host, now()));
    if let Some(id) = open.as_deref() {
        if let Some(held) = pace_gate(state, id) {
            return Some(held);
        }
    }
    if let Some(id) = open {
        tracing::info!(worker, host, action, approval = %id, measured = true, n_considered = 1,
            verdict = "outbound_browser_allowed", "outbound: an approved request lets this worker type on this site");
        return None;
    }
    tracing::warn!(worker, host, action, url = %clip(page_url, 200), measured = true, n_considered = 1,
        verdict = "outbound_browser_refused", "outbound: a worker tried to type on an outbound site with no approved request");
    Some((StatusCode::FORBIDDEN, Json(json!({
        "ok": false, "code": "outbound_needs_approval", "host": host, "action": action,
        "error": format!("{host} sends messages to people outside; typing there needs the owner's approval of the exact message first"),
        "next": "POST $AMUX_URL/api/outbound {channel, action, target_url, to, text, reason, attachments: [\"<absolute path of each file that goes with it>\"], context: {parent: {author, text, url}, thread: [...]}} with your X-Amux-Session; once the owner approves, you are told and this browser may type there for a while. Then POST /api/outbound/<id>/done {url}.",
    }))).into_response())
}

/// The refusal when a file of an approved message is no longer the one the
/// owner approved. That approval ends: the message goes back to held with a
/// new card, and the owner decides again once its worker has attached the
/// file as it is now. Every open approval on the site is checked, since the
/// typing does not say which message it is for.
fn files_gate(state: &AppState, worker: &str, host: &str) -> Option<Response> {
    let rows: Vec<Value> = {
        let conn = state.store.read().ok()?;
        let mut st = conn
            .prepare(&format!("SELECT {COLS} FROM outbound_requests WHERE worker = ?1 AND host = ?2 AND state = 'approved' AND COALESCE(window_until, 0) > ?3"))
            .ok()?;
        let rows = st.query_map(rusqlite::params![worker, host, now()], row_json).ok()?;
        rows.flatten().collect()
    };
    // Reading and hashing the files blocks, so it runs off the async worker
    // (land-gate review, 2026-12-22): a large attachment would otherwise hold
    // a runtime thread that accepts, handshakes and /health also need.
    let started = std::time::Instant::now();
    let found = crate::spawn_guard::off_worker(|| {
        rows.into_iter().find_map(|r| {
            let ch = super::outbound_files::changed(&super::outbound_files::of(&r["context"]));
            (!ch.is_empty()).then_some((r, ch))
        })
    });
    let took = started.elapsed();
    if took > std::time::Duration::from_millis(500) {
        tracing::warn!(worker, host, ms = took.as_millis() as u64, measured = true, n_considered = 1,
            verdict = "outbound_files_check_slow", "outbound: checking an approved message's files took over half a second");
    }
    let (row, bad_files) = found?;
    let id = row["id"].as_str().unwrap_or("").to_string();
    let what = super::outbound_files::changed_text(&bad_files);
    tracing::warn!(worker, id = %id, host, files = %what, measured = true, n_considered = bad_files.len(), verdict = "outbound_files_changed", at = "send",
        "outbound: a file changed after the owner approved the message; the approval ended and it is held again");
    let (st, r2) = (state.clone(), row.clone());
    tokio::spawn(async move { hold_again(&st, &r2).await });
    Some((StatusCode::CONFLICT, Json(json!({
        "ok": false, "code": "outbound_files_changed", "id": id, "files": bad_files,
        "error": format!("{what} since the owner approved {id}, so that approval no longer covers it. Do not send it."),
        "next": super::outbound_files::how_to_refile(&id),
    }))).into_response())
}

/// Put an approved message back to held, with a new card for the owner.
async fn hold_again(state: &AppState, row: &Value) {
    let Some(n) = row["id"].as_str().and_then(parse_id) else { return };
    let res = state
        .store
        .write_async(move |conn| {
            let k = conn.execute(
                "UPDATE outbound_requests SET state = 'held', decided_at = NULL, decided_by = '', decision_note = '', window_until = NULL
                 WHERE id = ?1 AND state = 'approved'",
                [n],
            )?;
            if k > 0 {
                // The touch it carries opens the same window, so it closes too.
                conn.execute(
                    "UPDATE crm_touches SET status = 'drafted', approved_by = '', approved_at = NULL, window_opened_at = NULL
                     WHERE id = (SELECT crm_touch FROM outbound_requests WHERE id = ?1) AND status = 'approved'",
                    [n],
                )?;
            }
            Ok(crate::db::WriteOutcome { applied: k > 0, events: if k > 0 { journal(n, MutationKind::Updated) } else { vec![] } })
        })
        .await;
    match res {
        Ok(r) if r.applied => file_card(row).await,
        Ok(_) => {}
        Err(e) => tracing::warn!(id = n, error = %e, measured = true, n_considered = 1, verdict = "outbound_hold_again_failed",
            "outbound: a message whose file changed could not be put back to held; its typing stays refused"),
    }
}

/// The owner's Needs-you card for a held request.
async fn file_card(row: &Value) {
    let s = |k: &str| row[k].as_str().unwrap_or("").to_string();
    let (id, worker, channel, action, host, text) = (s("id"), s("worker"), s("channel"), s("action"), s("host"), s("text"));
    let where_ = if s("to").is_empty() { s("target_url") } else { s("to") };
    let files = super::outbound_files::of(&row["context"]).len();
    let with = match files { 0 => String::new(), 1 => " with 1 file".into(), n => format!(" with {n} files") };
    crate::api::approval_cards::file(crate::api::approval_cards::Ask {
        kind: "outbound",
        item_id: id,
        requester: worker.clone(),
        title: format!("{worker}: {channel} {action} to {}: {}", clip(&where_, 60), clip(&text.replace('\n', " "), 70)),
        question: format!("Let {worker} send this {channel} {action}{with} to {}?", clip(&where_, 120)),
        unblocks: if server_sends(&channel) {
            format!("amux sends this {channel} message from your own account{}. You can edit it or schedule it first. Rejecting sends nothing.",
                row["send_at"].as_i64().map(|t| format!(" at the time {worker} proposed ({t})")).unwrap_or_default())
        } else {
            format!("{worker} may {} exactly this text{with} on {} for {} minutes. Rejecting tells it not to; nothing is sent.",
                if channel == "form" { "submit a form with" } else { "post" }, if host.is_empty() { channel.clone() } else { host.clone() }, window_s() / 60)
        },
        desc: context_desc(&row["context"]),
        ask_type: "customer_outbound",
        expires_at: None,
        meta: json!({"outbound": row["context"], "host": host}),
    })
    .await;
}

/// The pacing hold for typing under approval `label` (`OUT-<n>`), if this
/// account sent that kind of thing on that channel too recently or too often
/// today (api/outbound_pace.rs). The approval window is stretched to cover the
/// wait, so a paced message is late, never lost.
fn pace_gate(state: &AppState, label: &str) -> Option<Response> {
    if !super::outbound_pace::enabled() {
        return None;
    }
    let n = parse_id(label)?;
    let at = now();
    let conn = state.store.read().ok()?;
    let row = get_in(&conn, n).ok().flatten()?;
    let s = |k: &str| row[k].as_str().unwrap_or("").to_string();
    let (ch, kind, p) = super::outbound_pace::judge_outbound(&conn, &s("channel"), &s("action"), &s("account"), at, n);
    drop(conn);
    if p.allowed {
        return None;
    }
    let until = p.next_at + window_s();
    let store = state.store.clone();
    tokio::spawn(async move {
        if let Err(e) = store
            .write_async(move |c| {
                c.execute("UPDATE outbound_requests SET window_until = MAX(COALESCE(window_until, 0), ?2) WHERE id = ?1 AND state = 'approved'",
                    rusqlite::params![n, until])?;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            })
            .await
        {
            tracing::warn!(id = n, error = %e, measured = true, n_considered = 1, verdict = "outbound_paced_window_not_stretched",
                "outbound pacing: the approval window was not stretched to cover the wait; it may close before the slot");
        }
    });
    super::outbound_pace::log_held("browser_gate", label, &ch, kind, &p);
    Some((StatusCode::TOO_MANY_REQUESTS, Json(json!({
        "ok": false, "code": "outbound_paced", "id": label, "retry_at": p.next_at, "pace": p.to_json(&ch, kind),
        "error": format!("{}. Your approval {label} stays open until then; send it at that time.", p.explain(&ch, kind)),
    }))).into_response())
}

// ── Routes ─────────────────────────────────────────────────────────────────

fn caller(headers: &HeaderMap) -> Option<String> {
    headers.get("x-amux-session").and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

/// The `attachments` a request names, read and hashed off the async threads.
/// `None` when the request does not mention files.
async fn files_of(b: &Value) -> Result<Option<Vec<Value>>, String> {
    let Some(list) = b.get("attachments").cloned() else { return Ok(None) };
    tokio::task::spawn_blocking(move || super::outbound_files::read_list(&list))
        .await
        .map_err(|e| format!("the files could not be read: {e}"))?
        .map(Some)
}

/// POST /api/outbound: hold a direct outbound message for the owner.
pub(crate) async fn create(State(state): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    let Some(worker) = caller(&headers) else {
        return bad(StatusCode::BAD_REQUEST, "worker_required",
            "send X-Amux-Session: an outbound request is a worker's ask to the owner (the owner sends directly)".into());
    };
    let s = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let (channel, mut action, target, to) = (s("channel").to_ascii_lowercase(), s("action").to_ascii_lowercase(), s("target_url"), s("to"));
    let form = channel == super::outbound_form::CHANNEL;
    if form && action.is_empty() {
        action = "submit".into();
    }
    let filled = b.get("fields").and_then(Value::as_object).filter(|_| form).map(super::outbound_form::text_of);
    let text = [Some(s("text")), Some(s("body")), filled].into_iter().flatten().find(|t| !t.is_empty()).unwrap_or_default();
    let mut missing = Vec::new();
    for (k, v) in [("channel", &channel), ("action", &action), ("text", &text)] {
        if v.is_empty() {
            missing.push(k);
        }
    }
    if server_sends(&channel) && to.is_empty() {
        missing.push("to (the phone number or handle)");
    } else if form && host_of(&target).is_none() {
        missing.push("target_url (the page the form is on)");
    } else if target.is_empty() && to.is_empty() {
        missing.push("target_url or to");
    }
    // A time the worker proposes (the owner asked for it then); the owner
    // sees it and may change it when approving.
    let send_at = b.get("send_at").and_then(Value::as_f64).map(|v| v as i64).filter(|v| *v > now());
    let extra = caller_context(&b);
    if extra["reason"].as_str().unwrap_or("").is_empty() {
        missing.push("reason");
    }
    if !missing.is_empty() {
        return bad(StatusCode::BAD_REQUEST, "missing_fields", format!("required: {}", missing.join(", ")));
    }
    if text.chars().count() > MAX_TEXT {
        return bad(StatusCode::BAD_REQUEST, "text_too_long", format!("text is over {MAX_TEXT} characters"));
    }
    let files = match files_of(&b).await {
        Ok(f) => f.unwrap_or_default(),
        Err(e) => return bad(StatusCode::BAD_REQUEST, "bad_attachment", e),
    };
    if !files.is_empty() && server_sends(&channel) {
        return bad(StatusCode::BAD_REQUEST, "attachments_unsupported",
            format!("amux sends {channel} messages itself and sends text only; it cannot attach files. Nothing was filed."));
    }
    let ignored = unknown_fields(&b);
    if !ignored.is_empty() {
        tracing::warn!(worker = %worker, channel = %channel, fields = ?ignored, measured = true, n_considered = ignored.len(),
            verdict = "outbound_unknown_fields", "outbound: a request carried fields that are not kept, so the owner will not see them");
    }
    let host = if target.is_empty() {
        recipient_key(&channel, &to)
    } else {
        outbound_host(&target).map(str::to_string).or_else(|| host_of(&target)).unwrap_or_default()
    };
    let mut ctx = context(&channel, &action, &s("account"), &to, &target, "", &text, &worker, &extra);
    if !files.is_empty() {
        ctx["attachments"] = json!(files);
    }
    let touch = s("crm_touch");
    let at = now();
    // WHAT THIS PERSON WAS ALREADY SENT, ON EVERY CHANNEL (AF-1812, owner
    // 2026-12-11: "so nothing goes out twice"). The same channel and action
    // to the same person inside the window is a repeat: refused, or with a
    // resend_reason parked as one, which only the owner's override_duplicate
    // releases (decide below).
    let history = {
        let conn = state.store.read().ok();
        let who: Vec<String> = [to.clone(), target.clone()].into_iter().filter(|w| !w.is_empty()).collect();
        super::recipient_history::sends(&crate::config::amux_home(), conn.as_deref(), &who, super::recipient_history::DAYS)
    };
    let repeats = super::recipient_history::near_duplicate(&history, &channel, &action, &text, super::recipient_history::WINDOW_H, at);
    let resend_reason = s("resend_reason");
    if !repeats.is_empty() && resend_reason.is_empty() {
        tracing::warn!(worker = %worker, channel = %channel, action = %action, measured = true, n_considered = repeats.len(),
            verdict = "outbound_repeat_refused", "outbound: a request repeats a send to the same person; refused (AF-1812)");
        return (StatusCode::CONFLICT, Json(json!({
            "ok": false, "code": "outbound_already_sent",
            "error": format!("this person already got a {channel} {action} in the last {} hours", super::recipient_history::WINDOW_H),
            "already_sent": repeats, "sent_elsewhere": history,
            "next": "If it is deliberate, ask again with \"resend_reason\". That parks it as a repeat the owner must override; it does not send it.",
        }))).into_response();
    }
    ctx["sent_elsewhere"] = history;
    if !repeats.is_empty() {
        ctx["repeats"] = json!(repeats);
        ctx["resend_reason"] = json!(resend_reason);
    }
    // Pacing (api/outbound_pace.rs): past the account's daily limit for this
    // kind of message, the worker hears when the next one may go instead of
    // queuing another the owner would approve into a burst.
    if super::outbound_pace::enabled() {
        if let Some((ch, kind, p)) = state.store.read().ok().map(|c| super::outbound_pace::judge_outbound(&c, &channel, &action, &s("account"), at, 0)) {
            if p.why == Some("daily_cap") {
                super::outbound_pace::log_held("outbound_create", &worker, &ch, kind, &p);
                return (StatusCode::TOO_MANY_REQUESTS, Json(json!({
                    "ok": false, "code": "outbound_paced", "retry_at": p.next_at, "pace": p.to_json(&ch, kind),
                    "error": format!("{}. File it after then.", p.explain(&ch, kind)),
                }))).into_response();
            }
        }
    }
    let cell = std::sync::Arc::new(std::sync::Mutex::new(None::<(i64, bool)>));
    let w = cell.clone();
    let (wk, ch, ac, acct, rcp, tg, hs, tx, cx, tc) =
        (worker.clone(), channel.clone(), action.clone(), s("account"), to.clone(), target.clone(), host.clone(), text.clone(), ctx.to_string(), touch.clone());
    let sa = send_at;
    let res = state
        .store
        .write_async(move |conn| {
            // The same message asked again while it waits is the same request.
            let existing: Option<i64> = conn
                .query_row("SELECT id FROM outbound_requests WHERE worker=?1 AND channel=?2 AND action=?3 AND target_url=?4
                              AND recipient=?5 AND body=?6 AND state='held'",
                    rusqlite::params![wk, ch, ac, tg, rcp, tx], |r| r.get(0))
                .optional()?;
            if let Some(id) = existing {
                *w.lock().unwrap_or_else(|e| e.into_inner()) = Some((id, false));
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            }
            conn.execute(
                "INSERT INTO outbound_requests (worker, channel, action, account, recipient, target_url, host, body, context, crm_touch, created_at, send_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                rusqlite::params![wk, ch, ac, acct, rcp, tg, hs, tx, cx, tc, at, sa],
            )?;
            let made = conn.last_insert_rowid();
            *w.lock().unwrap_or_else(|e| e.into_inner()) = Some((made, true));
            Ok(crate::db::WriteOutcome { applied: true, events: journal(made, MutationKind::Created) })
        })
        .await;
    if let Err(e) = res {
        return bad(StatusCode::INTERNAL_SERVER_ERROR, "write_failed", format!("could not record the request: {e}; nothing was approved"));
    }
    let Some((n, fresh)) = *cell.lock().unwrap_or_else(|e| e.into_inner()) else {
        return bad(StatusCode::INTERNAL_SERVER_ERROR, "write_failed", "the request was not recorded".into());
    };
    let id = id_label(n);
    if !fresh {
        // The same words asked again with other files is a change to the
        // held message, never a silent keep of the files it had.
        let had = state.store.read().ok().and_then(|c| get_in(&c, n).ok().flatten()).map(|r| super::outbound_files::of(&r["context"])).unwrap_or_default();
        if b.get("attachments").is_some() && super::outbound_files::shas(&had) != super::outbound_files::shas(&files) {
            return (StatusCode::CONFLICT, Json(json!({"ok": false, "code": "held_with_other_files", "id": id,
                "error": format!("{id} already holds this message with other files; nothing changed"),
                "next": super::outbound_files::how_to_refile(&id)}))).into_response();
        }
    }
    if fresh {
        file_card(&json!({"id": id, "worker": worker, "channel": channel, "action": action, "host": host, "text": text, "to": to,
            "target_url": target, "send_at": send_at, "context": ctx}))
        .await;
        tracing::info!(worker = %worker, id = %id, channel = %channel, action = %action, host = %host, measured = true,
            n_considered = 1, verdict = "outbound_held", "outbound: a worker's direct outbound message waits for the owner");
    }
    (StatusCode::ACCEPTED, Json(json!({
        "ok": true, "id": id, "state": "held", "reused": !fresh, "attachments": files, "ignored_fields": ignored,
        "next": if server_sends(&channel) {
            "wait: the owner approves, edits or schedules it in Outbound and amux sends it itself. Do not send it yourself."
        } else {
            "wait: you are told when the owner approves or rejects it. Do not post it before then."
        },
        "edit": format!("to change it before the owner decides, POST /api/outbound/{id}/edit {{\"text\": \"<the whole new message>\"}} with your X-Amux-Session; do not file it again"),
        "withdraw": format!("to take it back before the owner decides, POST /api/outbound/{id}/withdraw {{\"reason\": \"...\"}} with your X-Amux-Session; only the owner approves"),
    }))).into_response()
}

#[derive(serde::Deserialize, Default)]
struct ListQ {
    state: Option<String>,
    worker: Option<String>,
    limit: Option<i64>,
}

async fn list(State(state): State<AppState>, Query(q): Query<ListQ>) -> Response {
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return bad(StatusCode::SERVICE_UNAVAILABLE, "store_unavailable", e.to_string()),
    };
    let sql = format!("SELECT {COLS} FROM outbound_requests WHERE (?1 = '' OR state = ?1) AND (?2 = '' OR worker = ?2) ORDER BY id DESC LIMIT ?3");
    let rows: Result<Vec<Value>, _> = conn.prepare(&sql).and_then(|mut st| {
        st.query_map(rusqlite::params![q.state.unwrap_or_default(), q.worker.unwrap_or_default(), q.limit.unwrap_or(100).clamp(1, 1000)], row_json)?
            .collect()
    });
    match rows {
        Ok(items) => Json(json!({"measured": true, "n_considered": items.len(), "items": items})).into_response(),
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, "read_failed", e.to_string()),
    }
}

async fn one(State(state): State<AppState>, AxPath(id): AxPath<String>) -> Response {
    let Some(n) = parse_id(&id) else { return bad(StatusCode::BAD_REQUEST, "bad_id", format!("{id} is not OUT-<n>")) };
    match state.store.read().map_err(|e| e.to_string()).and_then(|c| get_in(&c, n).map_err(|e| e.to_string())) {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => bad(StatusCode::NOT_FOUND, "not_found", format!("no {id}")),
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, "read_failed", e),
    }
}

/// What the owner may change when approving a message the server sends
/// itself ([`server_sends`]): the text, and when it goes out.
#[derive(Default, Clone, Debug)]
pub struct Edit {
    pub body: Option<String>,
    pub send_at: Option<i64>,
    /// The text the owner was shown when they decided. A worker may rewrite
    /// a held message ([`edit_route`]); an Approve made on earlier words is
    /// refused (`draft_edited_since_viewed`) so nothing goes out under the
    /// owner's approval that they did not see.
    pub seen: Option<String>,
    /// The sha256 of each file the owner was shown, in order. An approve made
    /// before the worker changed the files is refused, as with `seen`.
    pub seen_files: Option<Vec<String>>,
    /// The owner sends a request parked as a repeat anyway (AF-1812).
    pub override_duplicate: bool,
}

impl Edit {
    pub fn from_json(b: &Value) -> Self {
        Edit {
            body: b.get("body").and_then(Value::as_str).map(str::to_string),
            send_at: b.get("send_at").and_then(Value::as_f64).map(|v| v as i64),
            seen: b.get("seen").and_then(Value::as_str).map(str::to_string),
            seen_files: b.get("seen_files").and_then(Value::as_array)
                .map(|a| a.iter().map(|v| v.as_str().unwrap_or("").to_string()).collect()),
            override_duplicate: b.get("override_duplicate").and_then(Value::as_bool) == Some(true),
        }
    }
}

/// Decide a held request: the owner's approve or reject, through the card
/// (approval_cards dispatch) or these routes. A worker never decides.
pub async fn decide(state: &AppState, headers: &HeaderMap, id: &str, approve: bool, note: Option<String>) -> Response {
    decide_with(state, headers, id, approve, note, Edit::default()).await
}

pub async fn decide_with(state: &AppState, headers: &HeaderMap, id: &str, approve: bool, note: Option<String>, edit: Edit) -> Response {
    if let Some(w) = super::capabilities::acting_worker(&crate::config::amux_home(), headers) {
        return bad(StatusCode::FORBIDDEN, "worker_cannot_decide", format!("{w} is a worker; only a person decides {id}"));
    }
    if let Some(r) = crate::api::approval_cards::duties("outbound", id, headers) {
        return r;
    }
    let by = match super::human_proof::check(headers, if approve { "outbound_approve" } else { "outbound_reject" }) {
        super::human_proof::Verdict::Refused => return super::human_proof::refusal("outbound_decide"),
        super::human_proof::Verdict::Proven(p) => p.actor(),
        super::human_proof::Verdict::Unproven => "owner (unproven)".to_string(),
    };
    let Some(n) = parse_id(id) else { return bad(StatusCode::BAD_REQUEST, "bad_id", format!("{id} is not OUT-<n>")) };
    let at = now();
    let current = state.store.read().ok().and_then(|c| get_in(&c, n).ok().flatten());
    let channel = current.as_ref().and_then(|r| r["channel"].as_str().map(str::to_string)).unwrap_or_default();
    let direct = server_sends(&channel);
    // A message the worker posts itself takes the owner's edit (the worker is
    // told the exact words), not a time: it posts inside the approval window.
    if approve && !direct && edit.send_at.is_some() {
        return bad(StatusCode::BAD_REQUEST, "not_schedulable",
            format!("{id} is a {channel} message the worker posts itself; it cannot be scheduled"));
    }
    if let (true, Some(seen), Some(cur)) = (approve, edit.seen.as_deref(), current.as_ref().and_then(|r| r["text"].as_str())) {
        if seen.trim() != cur.trim() {
            tracing::info!(id = %id, measured = true, n_considered = 1, verdict = "outbound_approve_refused_edited",
                "outbound: an approve was made on words the worker has since changed");
            return (StatusCode::CONFLICT, Json(json!({"ok": false, "code": "draft_edited_since_viewed", "id": id,
                "error": "the worker changed this message after you opened it; read the new text, then decide again",
                "text": cur}))).into_response();
        }
    }
    // The approval covers the exact files (api/outbound_files.rs).
    let files = current.as_ref().map(|r| super::outbound_files::of(&r["context"])).unwrap_or_default();
    if approve && edit.seen_files.as_ref().is_some_and(|f| *f != super::outbound_files::shas(&files)) {
        tracing::info!(id = %id, measured = true, n_considered = files.len(), verdict = "outbound_approve_refused_edited",
            "outbound: an approve was made on files the worker has since changed");
        return bad(StatusCode::CONFLICT, "draft_edited_since_viewed",
            "the worker changed this message's files after you opened it; look at them again, then decide".into());
    }
    if approve && !files.is_empty() {
        let f2 = files.clone();
        let gone = match tokio::task::spawn_blocking(move || super::outbound_files::changed(&f2)).await {
            Ok(g) => g,
            Err(e) => return bad(StatusCode::INTERNAL_SERVER_ERROR, "files_unchecked", format!("the files could not be checked, so {id} was not approved: {e}")),
        };
        if !gone.is_empty() && current.as_ref().and_then(|r| r["state"].as_str()) == Some("held") {
            let what = super::outbound_files::changed_text(&gone);
            let filer = current.as_ref().and_then(|r| r["worker"].as_str()).unwrap_or("").to_string();
            let msg = format!("[amux outbound] the owner tried to approve {id}, but {what} since you filed it, so nothing was approved. Attach the right files again: {}",
                super::outbound_files::how_to_refile(id));
            let told = super::session_verbs::steer_enqueue_idempotent(state, &filer, &msg, "", "harness:outbound", &format!("outbound-files-{id}-{at}")).await;
            tracing::warn!(id = %id, worker = %filer, files = %what, told = told.is_ok(), measured = true, n_considered = files.len(),
                verdict = "outbound_files_changed", at = "approve", "outbound: approve refused: a file is not the one that was filed");
            return (StatusCode::CONFLICT, Json(json!({"ok": false, "code": "files_changed", "id": id, "files": gone, "worker_told": told.is_ok(),
                "error": format!("{what} since it was filed, so nothing was approved. {}", if told.is_ok() {
                    format!("{filer} was asked to attach the files again") } else { format!("{filer} could not be told; ask it to attach the files again") })}))).into_response();
        }
    }
    // A request parked as a repeat (create, AF-1812) goes out only on the
    // owner's explicit override; a plain approve is refused and says why.
    let repeats = current.as_ref().and_then(|r| r["context"]["repeats"].as_array().cloned()).unwrap_or_default();
    if approve && !repeats.is_empty() && !edit.override_duplicate {
        tracing::warn!(id = %id, measured = true, n_considered = repeats.len(), verdict = "outbound_approve_repeat_needs_override",
            "outbound: approve refused: the request repeats a send, and the approve did not override it (AF-1812)");
        return (StatusCode::CONFLICT, Json(json!({"ok": false, "code": "repeat_needs_override", "id": id,
            "error": "this repeats a send that already went to the same person; nothing was sent",
            "repeats": repeats, "how": "approve again with override_duplicate: true to send it anyway"}))).into_response();
    }
    let new_body = edit.body.as_deref().map(str::trim).filter(|b| !b.is_empty()).map(str::to_string);
    if new_body.as_ref().is_some_and(|b| b.chars().count() > MAX_TEXT) {
        return bad(StatusCode::BAD_REQUEST, "text_too_long", format!("text is over {MAX_TEXT} characters"));
    }
    // The owner's time wins; else the time the worker proposed; a time that
    // has already passed means now.
    // A message with a file goes when its worker runs the command again, so
    // it takes no time (carries_file).
    let file_row = carries_file(new_body.as_deref().or_else(|| current.as_ref().and_then(|r| r["text"].as_str())).unwrap_or(""));
    let send_at = edit.send_at.or_else(|| current.as_ref().and_then(|r| r["send_at"].as_i64())).filter(|t| *t > at && !(direct && file_row));
    let new_state = match (approve, direct, send_at.is_some()) {
        (false, _, _) => "rejected",
        (true, true, true) => "scheduled",
        (true, _, _) => "approved",
    };
    let until = if direct { at } else { at + window_s() };
    // The seen check is repeated inside the UPDATE, so an edit that lands
    // between the read above and this write cannot ride the approval out.
    let seen = if approve { edit.seen.as_deref().map(|t| t.trim().to_string()) } else { None };
    let touch_by = super::attribution::decider(headers);
    let (by2, note2, nb, st2) = (by.clone(), note.clone().unwrap_or_default(), new_body.clone(), new_state);
    let checked = super::outbound_files::shas(&files);
    let files_moved = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let moved = files_moved.clone();
    let res = state
        .store
        .write_async(move |conn| {
            // The files checked above are the ones this approval covers.
            if approve && get_in(conn, n)?.is_some_and(|r| super::outbound_files::shas(&super::outbound_files::of(&r["context"])) != checked) {
                moved.store(true, std::sync::atomic::Ordering::Relaxed);
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            }
            let n_rows = conn.execute(
                "UPDATE outbound_requests SET state = ?2, decided_at = ?3, decided_by = ?4, decision_note = ?5,
                   window_until = CASE WHEN ?2 = 'approved' THEN ?6 ELSE NULL END,
                   draft_body = CASE WHEN ?7 IS NOT NULL AND ?7 <> body THEN body ELSE draft_body END,
                   body = COALESCE(?7, body), send_at = ?8
                 WHERE id = ?1 AND state = 'held' AND (?9 IS NULL OR trim(body) = ?9)",
                rusqlite::params![n, st2, at, by2, note2, until, nb, send_at, seen],
            )?;
            if n_rows > 0 && approve {
                // A CRM touch filed through here is approved with it.
                conn.execute(
                    "UPDATE crm_touches SET status='approved', approved_by=?3, approved_at=?2, updated=?2
                     WHERE id = (SELECT crm_touch FROM outbound_requests WHERE id = ?1) AND status IN ('planned','drafted')",
                    rusqlite::params![n, at, touch_by],
                )?;
            }
            Ok(crate::db::WriteOutcome { applied: n_rows > 0, events: if n_rows > 0 { journal(n, MutationKind::Updated) } else { vec![] } })
        })
        .await;
    let applied = match res {
        Ok(r) => r.applied,
        Err(e) => return bad(StatusCode::INTERNAL_SERVER_ERROR, "write_failed", e.to_string()),
    };
    let row = state.store.read().ok().and_then(|c| get_in(&c, n).ok().flatten());
    let Some(row) = row else { return bad(StatusCode::NOT_FOUND, "not_found", format!("no {id}")) };
    if !applied {
        let moved = files_moved.load(std::sync::atomic::Ordering::Relaxed);
        if row["state"].as_str() == Some("held") && approve && (edit.seen.is_some() || moved) {
            tracing::info!(id = %id, measured = true, n_considered = 1, verdict = "outbound_approve_refused_edited",
                "outbound: an approve raced a worker's edit and was refused");
            return (StatusCode::CONFLICT, Json(json!({"ok": false, "code": "draft_edited_since_viewed", "id": id,
                "error": "the worker changed this message after you opened it; read the new text, then decide again",
                "text": row["text"]}))).into_response();
        }
        return (StatusCode::CONFLICT, Json(json!({"ok": false, "code": "not_held", "state": row["state"], "id": id}))).into_response();
    }
    let decision = if approve { "approved" } else { "rejected" };
    if new_body.as_deref().zip(current.as_ref().and_then(|r| r["text"].as_str())).is_some_and(|(a, b)| a != b.trim()) {
        super::attribution::note(&state.store, "outbound", id, "edited", &by, None).await;
    }
    crate::api::approval_cards::resolved("outbound", id, decision, &by, note.clone()).await;
    let worker = row["worker"].as_str().unwrap_or("").to_string();
    let host = row["host"].as_str().unwrap_or("").to_string();
    let edited = !row["draft_body"].as_str().unwrap_or("").is_empty();
    // A script-filed message with a file goes out only from the worker's own
    // run of its command, which has the file (carries_file).
    let by_script = approve && direct && carries_file(row["text"].as_str().unwrap_or(""));
    if by_script {
        tracing::info!(worker = %worker, id = %id, measured = true, n_considered = 1, verdict = "outbound_approved_for_script_resend",
            "outbound: an approved message names a file only its worker's send script has; the worker sends it, not the server");
    }
    let text = if by_script {
        format!(
            "[amux outbound] {id} approved by {by}: amux cannot attach the file itself. Run the same send command again now, with the same text and the same file, and it goes out once.{}{}",
            edited_notice(&row),
            note.as_deref().map(|n| format!("\nOwner's note: {n}")).unwrap_or_default()
        )
    } else if approve && direct {
        format!(
            "[amux outbound] {id} approved by {by}: amux sends your {channel} message itself{}. Do not send it yourself.{}{}",
            send_at.map(|t| format!(" at {}", chrono::DateTime::from_timestamp(t, 0).map(|d| d.with_timezone(&chrono::Local).format("%a %b %-d %-I:%M %p").to_string()).unwrap_or_else(|| t.to_string()))).unwrap_or_else(|| " now".into()),
            edited_notice(&row),
            note.as_deref().map(|n| format!("\nOwner's note: {n}")).unwrap_or_default()
        )
    } else if approve {
        format!(
            "[amux outbound] {id} approved by {by}: send your {} {} now, exactly as approved, within {} minutes ({} accepts your typing until then).{} When it is posted: curl -sk -X POST -H 'Content-Type: application/json' -H \"X-Amux-Session: $AMUX_SESSION\" -d '{{\"url\":\"<the post's URL>\"{}}}' $AMUX_URL/api/outbound/{id}/done{}{}",
            row["channel"].as_str().unwrap_or(""), row["action"].as_str().unwrap_or(""), window_s() / 60,
            if host.is_empty() { "the site".to_string() } else { host.clone() },
            match super::outbound_files::attach_text(&files) { t if t.is_empty() => t, t => t + "\n" },
            if files.is_empty() { "" } else { ",\"attachments\":[\"<each file name you attached>\"]" },
            edited_notice(&row),
            note.as_deref().map(|n| format!("\nOwner's note: {n}")).unwrap_or_default()
        )
    } else {
        format!("[amux outbound] {id} rejected by {by}: do not send it.{}", note.as_deref().map(|n| format!(" Owner's note: {n}")).unwrap_or_default())
    };
    let told = super::session_verbs::steer_enqueue_idempotent(state, &worker, &text, "", "harness:outbound", &format!("outbound-{decision}-{id}")).await;
    if let Err(e) = &told {
        tracing::warn!(worker = %worker, id = %id, error = %e, measured = true, n_considered = 1, verdict = "outbound_decision_undelivered",
            "outbound: the decision is recorded but the worker could not be told");
    }
    tracing::info!(worker = %worker, id = %id, decision, state = new_state, edited, by = %by, measured = true, n_considered = 1, verdict = "outbound_decided",
        "outbound: the owner decided a held outbound message");
    if new_state == "approved" && direct && !by_script {
        crate::runtime_jobs::outbound_sender::kick();
    }
    Json(json!({"ok": true, "id": id, "state": new_state, "send_at": row["send_at"], "edited": edited, "server_sends": direct && !by_script,
        "window_until": row["window_until"], "worker_told": told.is_ok(), "worker_told_error": told.err()})).into_response()
}

/// What the worker is told when the owner changed its words: its draft and the
/// text that goes out. A worker that posts the message itself must type the
/// second one (AF-1661). Empty when the owner approved the draft as written.
/// The outbound request's journal event: the state-events writer stores the
/// row as it stands after this write, so every edit, decision and send is a
/// version of the request (universal versioning, phase 3).
fn journal(n: i64, mutation: MutationKind) -> Vec<crate::db::PendingEvent> {
    vec![crate::db::PendingEvent {
        entity_type: amux_core::revision::EntityType::Other("outbound".into()),
        entity_id: n.to_string(),
        mutation,
        payload: None,
    }]
}

fn edited_notice(row: &Value) -> String {
    let draft = row["draft_body"].as_str().unwrap_or("");
    if draft.is_empty() {
        return String::new();
    }
    let sent = row["text"].as_str().unwrap_or("");
    format!("\nThe owner edited it. Your draft:\n<<<\n{draft}\n>>>\nWhat goes out:\n<<<\n{sent}\n>>>\n{}{}",
        super::edit_feedback::changes_text(draft, sent), super::edit_feedback::LEARN)
}

/// The server sent an approved message itself (a Telegram send): record it
/// and close its window, so one approval sends one message.
pub async fn mark_sent(state: &AppState, id: &str, worker: &str, note: &str) {
    let Some(n) = parse_id(id) else { return };
    let (wk, note, at) = (worker.to_string(), note.to_string(), now());
    let res = state
        .store
        .write_async(move |conn| {
            let k = conn.execute(
                "UPDATE outbound_requests SET state='sent', done_at=?3, result_note=?4, window_until=?3
                 WHERE id=?1 AND worker=?2 AND state='approved'",
                rusqlite::params![n, wk, at, note],
            )?;
            Ok(crate::db::WriteOutcome { applied: k > 0, events: if k > 0 { journal(n, MutationKind::Updated) } else { vec![] } })
        })
        .await;
    if let Err(e) = res {
        tracing::warn!(id, error = %e, measured = true, n_considered = 1, verdict = "outbound_mark_sent_failed",
            "outbound: a message was sent but its request could not be closed; its window stays open until it expires");
    }
}

fn reason_of(b: &Value) -> Option<String> {
    b.get("reason").and_then(Value::as_str).map(str::to_string)
}

/// POST /api/outbound/<id>/approve {reason?, body?, send_at?}: `body` and
/// `send_at` (unix seconds) only for a message the server sends itself.
async fn approve_route(State(state): State<AppState>, headers: HeaderMap, AxPath(id): AxPath<String>, b: Option<Json<Value>>) -> Response {
    let b = b.map(|Json(v)| v).unwrap_or(Value::Null);
    decide_with(&state, &headers, &id, true, reason_of(&b), Edit::from_json(&b)).await
}

async fn reject_route(State(state): State<AppState>, headers: HeaderMap, AxPath(id): AxPath<String>, b: Option<Json<Value>>) -> Response {
    let b = b.map(|Json(v)| v).unwrap_or(Value::Null);
    decide(&state, &headers, &id, false, reason_of(&b)).await
}

/// POST /api/outbound/<id>/cancel {reason?}: the owner calls off a scheduled
/// send before it goes out. Nothing is sent and the worker is told.
async fn cancel_route(State(state): State<AppState>, headers: HeaderMap, AxPath(id): AxPath<String>, b: Option<Json<Value>>) -> Response {
    if let Some(w) = super::capabilities::acting_worker(&crate::config::amux_home(), &headers) {
        return bad(StatusCode::FORBIDDEN, "worker_cannot_decide", format!("{w} is a worker; only a person cancels {id}"));
    }
    let Some(n) = parse_id(&id) else { return bad(StatusCode::BAD_REQUEST, "bad_id", format!("{id} is not OUT-<n>")) };
    let note = b.map(|Json(v)| v).as_ref().and_then(reason_of).unwrap_or_default();
    let (at, nt) = (now(), note.clone());
    let res = state
        .store
        .write_async(move |conn| {
            let k = conn.execute(
                "UPDATE outbound_requests SET state='cancelled', done_at=?2, result_note='cancelled before it was sent', decision_note=CASE WHEN ?3='' THEN decision_note ELSE ?3 END
                 WHERE id=?1 AND state IN ('scheduled', 'approved')",
                rusqlite::params![n, at, nt],
            )?;
            Ok(crate::db::WriteOutcome { applied: k > 0, events: if k > 0 { journal(n, MutationKind::Updated) } else { vec![] } })
        })
        .await;
    let row = state.store.read().ok().and_then(|c| get_in(&c, n).ok().flatten());
    match res {
        Ok(r) if r.applied => {
            let worker = row.as_ref().and_then(|r| r["worker"].as_str().map(str::to_string)).unwrap_or_default();
            let text = format!("[amux outbound] {id} was cancelled by the owner before it went out: nothing was sent.{}",
                if note.is_empty() { String::new() } else { format!(" Owner's note: {note}") });
            if let Err(e) = super::session_verbs::steer_enqueue_idempotent(&state, &worker, &text, "", "harness:outbound", &format!("outbound-cancelled-{id}")).await {
                tracing::warn!(worker = %worker, id = %id, error = %e, measured = true, n_considered = 1, verdict = "outbound_decision_undelivered",
                    "outbound: the cancel is recorded but the worker could not be told");
            }
            super::attribution::note(&state.store, "outbound", &id, "cancelled", &super::attribution::decider(&headers), None).await;
            tracing::info!(id = %id, worker = %worker, measured = true, n_considered = 1, verdict = "outbound_cancelled",
                "outbound: the owner cancelled a scheduled message before it was sent");
            Json(json!({"ok": true, "id": id, "state": "cancelled"})).into_response()
        }
        Ok(_) => (StatusCode::CONFLICT, Json(json!({"ok": false, "code": "not_cancellable", "id": id,
            "state": row.as_ref().map(|r| r["state"].clone()).unwrap_or(Value::Null),
            "error": "only a scheduled or approved message that has not started sending can be cancelled"}))).into_response(),
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, "write_failed", e.to_string()),
    }
}

/// POST /api/outbound/<id>/withdraw {reason?}: the worker that filed a held
/// message takes it back before the owner decides (owner, 2026-12-14: "Make
/// sure workers can edit/delete their own outbound stuff just never approve").
/// A worker could edit a held message and never drop one: mxp-tailspin
/// tried to withdraw OUT-24 and found no route, so it sat in the owner's queue.
/// Only the filing worker, only while held. The record is kept as `withdrawn`,
/// its approval card is resolved, and approving it afterwards is refused (the
/// approve write requires `held`). The owner still rejects with /reject.
async fn withdraw_route(State(state): State<AppState>, headers: HeaderMap, AxPath(id): AxPath<String>, b: Option<Json<Value>>) -> Response {
    let Some(worker) = caller(&headers) else {
        return bad(StatusCode::BAD_REQUEST, "worker_required",
            "send X-Amux-Session: the worker that filed the message withdraws it; the owner rejects it in Outbound".into());
    };
    let Some(n) = parse_id(&id) else { return bad(StatusCode::BAD_REQUEST, "bad_id", format!("{id} is not OUT-<n>")) };
    let note = b.map(|Json(v)| v).as_ref().and_then(reason_of).unwrap_or_default();
    let Some(row) = state.store.read().ok().and_then(|c| get_in(&c, n).ok().flatten()) else {
        return bad(StatusCode::NOT_FOUND, "not_found", format!("no {id}"));
    };
    let owner_of = row["worker"].as_str().unwrap_or("").to_string();
    let refuse = |code: StatusCode, why: &'static str, msg: String| {
        tracing::info!(worker = %worker, id = %id, why, measured = true, n_considered = 1, verdict = "outbound_withdraw_refused",
            "outbound: a worker's withdraw of a held message was refused");
        bad(code, why, msg)
    };
    if !owner_of.eq_ignore_ascii_case(&worker) {
        return refuse(StatusCode::FORBIDDEN, "not_the_filing_worker", format!("only {owner_of}, the worker that filed {id}, can withdraw it"));
    }
    let (at, w, nt) = (now(), worker.clone(), note.clone());
    let res = state
        .store
        .write_async(move |conn| {
            let k = conn.execute(
                "UPDATE outbound_requests SET state='withdrawn', done_at=?2,
                        result_note='withdrawn by ' || ?3 || ' before the owner decided; nothing was sent',
                        decision_note=CASE WHEN ?4='' THEN decision_note ELSE ?4 END
                 WHERE id=?1 AND worker=?3 COLLATE NOCASE AND state='held'",
                rusqlite::params![n, at, w, nt],
            )?;
            Ok(crate::db::WriteOutcome { applied: k > 0, events: if k > 0 { journal(n, MutationKind::Updated) } else { vec![] } })
        })
        .await;
    match res {
        Ok(r) if r.applied => {
            crate::api::approval_cards::resolved("outbound", &id, "rejected", &worker,
                Some(format!("withdrawn by {worker}, the worker that filed it{}", if note.is_empty() { String::new() } else { format!(": {note}") }))).await;
            tracing::info!(id = %id, worker = %worker, measured = true, n_considered = 1, verdict = "outbound_withdrawn",
                "outbound: the filing worker withdrew a held message before the owner decided");
            Json(json!({"ok": true, "id": id, "state": "withdrawn", "sent": false,
                "note": "withdrawn before the owner decided; nothing was sent and the record is kept"})).into_response()
        }
        Ok(_) => {
            let st_now = state.store.read().ok().and_then(|c| get_in(&c, n).ok().flatten())
                .and_then(|r| r["state"].as_str().map(str::to_string)).unwrap_or_else(|| "?".into());
            refuse(StatusCode::CONFLICT, "not_held", format!("{id} is {st_now}: only a message still waiting for the owner can be withdrawn"))
        }
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, "write_failed", e.to_string()),
    }
}

/// POST /api/outbound/<id>/edit {text, send_at?, reason?}: the worker that
/// filed a held message rewrites it before the owner decides (owner,
/// 2026-12-07: "Workers responsible for an outbound should be able to edit
/// its outbound pre-approved"). Only that worker, only while it is held. The
/// owner sees the new words in Outbound and on the card, and an Approve made
/// on the earlier words is refused ([`Edit::seen`]).
///
/// Verdicts: outbound_worker_edited, outbound_edit_refused.
async fn edit_route(State(state): State<AppState>, headers: HeaderMap, AxPath(id): AxPath<String>, b: Option<Json<Value>>) -> Response {
    let Some(worker) = caller(&headers) else {
        return bad(StatusCode::BAD_REQUEST, "worker_required",
            "send X-Amux-Session: the worker that filed the message edits it; the owner edits as part of Approve in Outbound".into());
    };
    let Some(n) = parse_id(&id) else { return bad(StatusCode::BAD_REQUEST, "bad_id", format!("{id} is not OUT-<n>")) };
    let b = b.map(|Json(v)| v).unwrap_or(Value::Null);
    let s = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let text = [s("text"), s("body")].into_iter().find(|t| !t.is_empty()).unwrap_or_default();
    let send_at = b.get("send_at").and_then(Value::as_f64).map(|v| v as i64);
    let reason = s("reason");
    let files = match files_of(&b).await {
        Ok(f) => f,
        Err(e) => return bad(StatusCode::BAD_REQUEST, "bad_attachment", e),
    };
    if text.is_empty() && send_at.is_none() && reason.is_empty() && files.is_none() {
        return bad(StatusCode::BAD_REQUEST, "nothing_to_change",
            format!("send {{\"text\": \"<the whole new message>\"}} (and/or send_at, reason, attachments: the full list of file paths). To drop it, POST /api/outbound/{id}/withdraw."));
    }
    if text.chars().count() > MAX_TEXT {
        return bad(StatusCode::BAD_REQUEST, "text_too_long", format!("text is over {MAX_TEXT} characters"));
    }
    if send_at.is_some_and(|t| t <= now()) {
        return bad(StatusCode::BAD_REQUEST, "send_at_past", "send_at is in the past; leave it out to let the owner pick".into());
    }
    let Some(row) = state.store.read().ok().and_then(|c| get_in(&c, n).ok().flatten()) else {
        return bad(StatusCode::NOT_FOUND, "not_found", format!("no {id}"));
    };
    let owner_of = row["worker"].as_str().unwrap_or("").to_string();
    let refuse = |code: StatusCode, why: &'static str, msg: String| {
        tracing::info!(worker = %worker, id = %id, why, measured = true, n_considered = 1, verdict = "outbound_edit_refused",
            "outbound: a worker's edit of a held message was refused");
        bad(code, why, msg)
    };
    if !owner_of.eq_ignore_ascii_case(&worker) {
        return refuse(StatusCode::FORBIDDEN, "not_the_filing_worker", format!("only {owner_of}, the worker that filed {id}, can edit it"));
    }
    if row["state"].as_str() != Some("held") {
        return refuse(StatusCode::CONFLICT, "not_held", format!("{id} is {}: the owner already decided it, so its words are fixed. File a new request if it must change.",
            row["state"].as_str().unwrap_or("?")));
    }
    let mut ctx = row["context"].clone();
    if !ctx.is_object() {
        ctx = json!({});
    }
    let before = row["text"].as_str().unwrap_or("").to_string();
    let new_text = if text.is_empty() { before.clone() } else { text };
    ctx["text"] = json!(new_text);
    if !reason.is_empty() {
        ctx["reason"] = json!(clip(&reason, 2000));
    }
    if files.as_ref().is_some_and(|f| !f.is_empty()) && server_sends(row["channel"].as_str().unwrap_or("")) {
        return refuse(StatusCode::BAD_REQUEST, "attachments_unsupported", "amux sends this channel itself and sends text only; it cannot attach files".into());
    }
    let refiled = files.is_some();
    if let Some(f) = files {
        ctx["attachments"] = json!(f);
    }
    let edits = ctx["worker_edits"].as_i64().unwrap_or(0) + 1;
    ctx["worker_edits"] = json!(edits);
    ctx["edited_at"] = json!(now());
    let (nt, cx, sa, wk) = (new_text.clone(), ctx.clone(), send_at, worker.clone());
    let res = state
        .store
        .write_async(move |conn| {
            let k = conn.execute(
                "UPDATE outbound_requests SET body = ?3, context = ?4, send_at = COALESCE(?5, send_at)
                 WHERE id = ?1 AND worker = ?2 AND state = 'held'",
                rusqlite::params![n, wk, nt, cx.to_string(), sa],
            )?;
            if k > 0 {
                // The card's copy of the message, which Needs you shows.
                conn.execute(
                    "UPDATE _amux_approval_cards SET meta = json_set(meta, '$.outbound', json(?2))
                     WHERE approval_ref = ?1 AND decided_at IS NULL",
                    rusqlite::params![crate::api::approval_cards::approval_ref("outbound", &id_label(n)), cx.to_string()],
                )?;
            }
            Ok(crate::db::WriteOutcome { applied: k > 0, events: if k > 0 { journal(n, MutationKind::Updated) } else { vec![] } })
        })
        .await;
    match res {
        Ok(r) if r.applied => {
            super::attribution::note(&state.store, "outbound", &id, "edited", &worker, None).await;
            tracing::info!(worker = %worker, id = %id, edits, before_chars = before.chars().count(), after_chars = new_text.chars().count(),
                rescheduled = send_at.is_some(), refiled, files = super::outbound_files::of(&ctx).len(), measured = true, n_considered = 1, verdict = "outbound_worker_edited",
                "outbound: the filing worker rewrote a held message before the owner decided");
            Json(json!({"ok": true, "id": id, "state": "held", "edits": edits, "attachments": super::outbound_files::of(&ctx),
                "unchanged": before == new_text && send_at.is_none() && reason.is_empty() && !refiled,
                "note": "still waiting for the owner, who now sees the new text; an approve made on the old text is refused"})).into_response()
        }
        Ok(_) => refuse(StatusCode::CONFLICT, "not_held", format!("{id} was decided while you edited it; nothing changed")),
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, "write_failed", e.to_string()),
    }
}

/// POST /api/outbound/<id>/done {url?, note?, failed?, attachments?}: the worker reports the
/// approved message posted (or that it could not post it). Closes the window.
async fn done(State(state): State<AppState>, headers: HeaderMap, AxPath(id): AxPath<String>, b: Option<Json<Value>>) -> Response {
    let Some(worker) = caller(&headers) else {
        return bad(StatusCode::BAD_REQUEST, "worker_required", "send X-Amux-Session".into());
    };
    let Some(n) = parse_id(&id) else { return bad(StatusCode::BAD_REQUEST, "bad_id", format!("{id} is not OUT-<n>")) };
    let b = b.map(|Json(v)| v).unwrap_or(Value::Null);
    let s = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let failed = b.get("failed").and_then(Value::as_bool).unwrap_or(false);
    let (url, note, at, wk) = (clip(&s("url"), 1000), clip(&s("note"), 2000), now(), worker.clone());
    // Which of the approved files went: the ones the worker names (by path or
    // name), or an honest "not reported" beside the files it was to attach.
    let ctx = state.store.read().ok().and_then(|c| get_in(&c, n).ok().flatten()).map(|r| r["context"].clone()).unwrap_or_else(|| json!({}));
    let sent = super::outbound_files::sent_record(&super::outbound_files::of(&ctx), b.get("attachments"), failed);
    if let Some(sf) = sent.as_ref().filter(|sf| !failed && (sf["reported"] == json!(false) || sf["missing"] != json!([]) || sf["not_approved"] != json!([]))) {
        tracing::warn!(worker = %worker, id = %id, files = %sf, measured = true, n_considered = 1, verdict = "outbound_sent_files_differ",
            "outbound: the worker's report does not say that exactly the approved files went");
    }
    let sent_json = sent.as_ref().map(Value::to_string);
    let res = state
        .store
        .write_async(move |conn| {
            let n_rows = conn.execute(
                "UPDATE outbound_requests SET state = ?3, done_at = ?4, result_url = ?5, result_note = ?6, window_until = ?4,
                   context = CASE WHEN ?7 IS NULL THEN context ELSE json_set(context, '$.sent_files', json(?7)) END
                 WHERE id = ?1 AND worker = ?2 AND state = 'approved'",
                rusqlite::params![n, wk, if failed { "failed" } else { "sent" }, at, url, note, sent_json],
            )?;
            Ok(crate::db::WriteOutcome { applied: n_rows > 0, events: if n_rows > 0 { journal(n, MutationKind::Updated) } else { vec![] } })
        })
        .await;
    match res {
        Ok(r) if r.applied => {
            super::attribution::note(&state.store, "outbound", &id, if failed { "failed" } else { "sent" }, &worker, None).await;
            tracing::info!(worker = %worker, id = %id, failed, measured = true, n_considered = 1,
                verdict = if failed { "outbound_failed" } else { "outbound_sent" }, "outbound: the worker reported an approved message");
            Json(json!({"ok": true, "id": id, "state": if failed { "failed" } else { "sent" }, "sent_files": sent})).into_response()
        }
        Ok(_) => {
            let st = state.store.read().ok().and_then(|c| get_in(&c, n).ok().flatten());
            (StatusCode::CONFLICT, Json(json!({"ok": false, "code": "not_approved",
                "error": format!("{id} is not an approved request of {worker}'s"),
                "state": st.as_ref().map(|r| r["state"].clone()).unwrap_or(Value::Null)}))).into_response()
        }
        Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, "write_failed", e.to_string()),
    }
}

/// POST /api/outbound/check {url, action, key?, script?, selector?, index?, x?,
/// y?, form?}: the browser route driver and the CDP skill ask before a write.
/// 200 when allowed, else the gate's 403. A 200 with `probe` means this action
/// may submit a website form: run it in the page and ask again with its answer
/// as `form` (api/outbound_form.rs).
async fn check(State(state): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    let worker = caller(&headers).unwrap_or_default();
    let url = b.get("url").and_then(Value::as_str).unwrap_or("");
    let action = b.get("action").and_then(Value::as_str).unwrap_or("");
    match browser_gate(&state, &worker, url, action, &b) {
        Some(refused) => refused,
        None if action == "navigate" && super::outbound_form::sends_by_address(url) => bad(StatusCode::FORBIDDEN, "form_by_address",
            "opening this address sends a form to someone outside; open the form, fill it in and submit it, so it can be approved".into()),
        None => match b.get("form") {
            Some(form) => super::outbound_form::gate(&state, &worker, url, action, form).await
                .unwrap_or_else(|| Json(json!({"ok": true, "allowed": true})).into_response()),
            None => Json(json!({"ok": true, "allowed": true, "outbound_host": outbound_host(url),
                "probe": super::outbound_form::probe(url, action, &b)})).into_response(),
        },
    }
}

/// The last ten digits of a phone number, for comparing two spellings.
fn phone_key(s: &str) -> String {
    let d: String = s.chars().filter(char::is_ascii_digit).collect();
    d[d.len().saturating_sub(10)..].to_string()
}

/// A text the server itself is sending right now through a send script, for
/// an approval it already holds (the outbound sender claimed the row, or the
/// CRM sender runs an approved touch). The script asks the text gate before it
/// types, and by then the row reads `sending`, so the gate found no approved
/// row and held the same words again as a new request under the script's
/// fallback name (OUT-48 to OUT-51, 2026-12-23: approving a WhatsApp send
/// re-held it and nothing went out). One release lets exactly one gate call
/// through for this channel, recipient and text, and lapses with its guard.
struct ServerRelease {
    n: u64,
    channel: String,
    to: String,
    text: String,
}

fn server_releases() -> &'static std::sync::Mutex<Vec<ServerRelease>> {
    static R: std::sync::OnceLock<std::sync::Mutex<Vec<ServerRelease>>> = std::sync::OnceLock::new();
    R.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

fn norm_text(t: &str) -> String {
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Held while the server's own send script runs; dropping it withdraws an
/// unused release.
pub struct ServerReleaseGuard(u64);

impl Drop for ServerReleaseGuard {
    fn drop(&mut self) {
        if let Ok(mut r) = server_releases().lock() {
            r.retain(|x| x.n != self.0);
        }
    }
}

/// Let the server's own send of this exact text to this recipient pass the
/// text gate once, while the guard lives.
pub fn release_server_send(channel: &str, to: &str, text: &str) -> ServerReleaseGuard {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut r) = server_releases().lock() {
        r.push(ServerRelease { n, channel: channel.to_ascii_lowercase(), to: phone_key(to), text: norm_text(text) });
    }
    ServerReleaseGuard(n)
}

/// Spend a release that matches, if the server holds one.
pub fn take_server_release(channel: &str, to: &str, text: &str) -> bool {
    let (ch, k, t) = (channel.to_ascii_lowercase(), phone_key(to), norm_text(text));
    let Ok(mut r) = server_releases().lock() else { return false };
    match r.iter().position(|x| x.channel == ch && x.to == k && x.text == t && !k.is_empty()) {
        Some(i) => {
            r.remove(i);
            true
        }
        None => false,
    }
}

/// A text the send script filed for a message with a file: it ends with the
/// `[file: <name>]` the script appends. The server cannot attach that file (it
/// never had the path), so it does not send such a message itself; the
/// worker's own run of the same command spends the approval and attaches it.
pub fn carries_file(text: &str) -> bool {
    let t = text.trim_end();
    t.ends_with(']') && t.rfind("[file: ").is_some_and(|i| !t[i..].contains('\n'))
}

/// POST /api/outbound/text-gate {channel, to, text, reason?}: the check the
/// send scripts (~/.amux/imessage/send-imessage.sh, ~/.amux/whatsapp/
/// send-whatsapp.sh) make before a text leaves (owner, 12-04 via
/// gtm-campaigns: "route outbound iMessage and WhatsApp sends through the
/// amux approval flow ... exact recipient + exact text").
///
/// - 200 `allowed` to the owner's own number (AMUX_OWNER_PHONE): exempt.
/// - 200 `allowed` when the owner approved this exact text to this recipient:
///   the approval is spent (state `sent`), so one approval sends one text.
/// - 403 `held` otherwise: the text is filed as a held outbound request with
///   an approval card, and the script sends nothing. Run the same send again
///   once the owner approves it.
///
/// Verdicts: outbound_text_owner_exempt, outbound_text_released, outbound_held
/// (from the hold itself).
async fn text_gate(State(state): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    let s = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let (channel, to, text) = (s("channel").to_ascii_lowercase(), s("to"), s("text"));
    if !matches!(channel.as_str(), "imessage" | "sms" | "whatsapp") || to.is_empty() || text.is_empty() {
        return bad(StatusCode::BAD_REQUEST, "bad_text", "channel (imessage, sms or whatsapp), to and text are required".into());
    }
    let owner = crate::config::parse_env_file(&crate::config::amux_home().join("server.env")).get("AMUX_OWNER_PHONE").cloned()
        .or_else(|| std::env::var("AMUX_OWNER_PHONE").ok()).map(|p| phone_key(&p)).unwrap_or_default();
    if owner.len() >= 7 && phone_key(&to) == owner {
        tracing::info!(channel = %channel, measured = true, n_considered = 1, verdict = "outbound_text_owner_exempt",
            "outbound: a text to the owner's own number needs no approval");
        return Json(json!({"ok": true, "allowed": true, "why": "the owner's own number"})).into_response();
    }
    if take_server_release(&channel, &to, &text) {
        tracing::info!(channel = %channel, measured = true, n_considered = 1, verdict = "outbound_text_server_release",
            "outbound: the server's own send of a message it holds an approval for passed the text gate once");
        return Json(json!({"ok": true, "allowed": true, "why": "amux is sending a message the owner approved"})).into_response();
    }
    let norm = norm_text;
    let want = norm(&text);
    let rows: Vec<(i64, String, String)> = match state.store.read() {
        Ok(c) => c
            .prepare("SELECT id, worker, body FROM outbound_requests WHERE channel=?1 AND recipient=?2 AND state='approved' ORDER BY id DESC LIMIT 50")
            .and_then(|mut st| st.query_map(rusqlite::params![channel, to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect())
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    let approved = rows.into_iter().find(|(_, _, body)| norm(body) == want).map(|(id, w, _)| (id, w));
    if let Some((n, worker)) = approved {
        let id = id_label(n);
        // Spend the approval atomically: only the caller whose UPDATE moves it
        // from approved to sent may send, so two sends at once (a scheduled
        // retry and a manual one) cannot both go out on one approval (land
        // review F1).
        let (note, at) = (format!("{channel} text sent by the send script"), now());
        let spent = state.store.write_async(move |conn| {
            let k = conn.execute(
                "UPDATE outbound_requests SET state='sent', done_at=?2, result_note=?3, window_until=?2 WHERE id=?1 AND state='approved'",
                rusqlite::params![n, at, note],
            )?;
            Ok(crate::db::WriteOutcome { applied: k > 0, events: if k > 0 { journal(n, MutationKind::Updated) } else { vec![] } })
        }).await;
        if !spent.as_ref().is_ok_and(|r| r.applied) {
            tracing::info!(id = %id, measured = true, n_considered = 1, verdict = "outbound_text_already_spent",
                "outbound: another send spent this approval first; this one is not sent");
            return bad(StatusCode::CONFLICT, "approval_spent", format!("{id} was already used to send this text; nothing more is sent"));
        }
        tracing::info!(id = %id, worker = %worker, channel = %channel, measured = true, n_considered = 1, verdict = "outbound_text_released",
            "outbound: an approved text to this exact recipient with this exact text is sent once");
        return Json(json!({"ok": true, "allowed": true, "id": id, "why": "the owner approved this exact text"})).into_response();
    }
    let reason = [s("reason"), s("why")].into_iter().find(|r| !r.is_empty())
        .unwrap_or_else(|| format!("a {channel} text through the send script"));
    let held = create(State(state), headers, Json(json!({"channel": channel, "action": "message", "to": to, "text": text, "reason": reason}))).await;
    if held.status() != StatusCode::ACCEPTED {
        return held;
    }
    let v: Value = axum::body::to_bytes(held.into_body(), 1 << 20).await.ok()
        .and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    (StatusCode::FORBIDDEN, Json(json!({
        "ok": false, "allowed": false, "held": true, "id": v["id"], "reused": v["reused"],
        "error": format!("held for the owner's approval as {}; nothing was sent", v["id"].as_str().unwrap_or("?")),
        "next": "once the owner approves it you are told; then run the same send again with the exact same text",
    }))).into_response()
}

pub fn routes() -> Router<AppState> {
    use axum::routing::{get, post};
    Router::new()
        .route("/api/outbound/check", post(check))
        .route("/api/outbound/text-gate", post(text_gate))
        .route("/api/outbound", get(list).post(create))
        .route("/api/outbound/{id}", get(one))
        .route("/api/outbound/{id}/attachments/{index}", get(super::outbound_files::open))
        .route("/api/outbound/{id}/approve", post(approve_route))
        .route("/api/outbound/{id}/reject", post(reject_route))
        .route("/api/outbound/{id}/cancel", post(cancel_route))
        .route("/api/outbound/{id}/done", post(done))
        .route("/api/outbound/{id}/edit", post(edit_route))
        .route("/api/outbound/{id}/withdraw", post(withdraw_route))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_pages_need_no_approval_and_messaging_pages_still_do() {
        for u in [
            "https://x.com/i/oauth2/authorize?response_type=code&client_id=a",
            "https://www.instagram.com/consent/?flow=ig_biz_login_oauth",
            "https://www.instagram.com/oauth/authorize?client_id=1",
            "https://www.instagram.com/accounts/manage_access/",
            "https://www.linkedin.com/oauth/v2/authorization?client_id=1",
            "https://www.facebook.com/v21.0/dialog/oauth?client_id=1",
            "https://developers.facebook.com/apps/1/roles/roles/",
            "https://developer.x.com/en/portal/dashboard",
            "https://x.com/i/flow/login",
            "https://www.instagram.com/accounts/login/?next=%2F",
            "https://www.instagram.com/accounts/password/reset/",
            "https://www.linkedin.com/uas/login?session_redirect=x",
            "https://www.linkedin.com/checkpoint/challenge/abc",
            "https://business.facebook.com/business/loginpage/?next=x",
            "https://www.facebook.com/login.php?next=x",
        ] {
            assert!(setup_page(u).is_some(), "{u} is setup");
        }
        for u in [
            "https://x.com/compose/post",
            "https://x.com/messages/123",
            "https://x.com/i/oauth2x",
            "https://x.com/login_help_someone",
            "https://www.instagram.com/accounts/edit/",
            "https://www.instagram.com/direct/inbox/",
            "https://www.linkedin.com/feed/",
            "https://www.linkedin.com/messaging/thread/1",
            "https://www.facebook.com/messages/t/1",
            "https://business.facebook.com/latest/inbox",
            "https://app.slack.com/client/T1/C1",
        ] {
            assert_eq!(setup_page(u), None, "{u} reaches people and stays gated");
        }
    }

    #[test]
    fn outbound_sites_are_matched_by_host_and_subdomain() {
        assert_eq!(outbound_host("https://x.com/someone/status/1"), Some("x.com"));
        assert_eq!(outbound_host("https://mobile.twitter.com/a"), Some("x.com"));
        assert_eq!(outbound_host("https://www.linkedin.com/feed/update/urn:li:activity:1"), Some("linkedin.com"));
        assert_eq!(outbound_host("https://old.reddit.com/r/rust"), Some("reddit.com"));
        assert_eq!(outbound_host("https://app.slack.com/client/T1/C1"), Some("app.slack.com"));
        assert_eq!(outbound_host("https://mixpeek.com/demo"), None);
        assert_eq!(outbound_host("https://notx.com/"), None, "a host that only ends in the name is not the site");
        assert_eq!(outbound_host("https://slack.com/pricing"), None, "only Slack's app sends messages");
        assert_eq!(outbound_host("https://mixpeek.slack.com/archives/C08/p1797933203256889"), Some("app.slack.com"),
            "a workspace permalink is the same surface as the client");
        assert_eq!(outbound_host("https://api.slack.com/methods"), None, "Slack's docs are not a workspace");
        assert_eq!(outbound_host("https://a.b.slack.com/"), None, "a workspace is one label");
    }

    #[test]
    fn writing_actions_are_told_apart_from_reading_ones() {
        assert!(action_writes("type", &json!({"text": "hi"})));
        assert!(action_writes("input", &json!({"text": "hi"})));
        assert!(action_writes("key", &json!({"key": "Meta+v"})));
        assert!(!action_writes("key", &json!({"key": "Enter"})), "Enter alone sends nothing that was not typed");
        for k in ["h", "shift+h", "Space", "?"] {
            assert!(action_writes("key", &json!({"key": k})), "{k}: a message can be typed one key at a time");
        }
        for k in ["cmd+a", "shift+Tab", "ArrowLeft", "Delete"] {
            assert!(!action_writes("key", &json!({"key": k})), "{k}");
        }
        assert!(action_writes("dialog", &json!({"accept": true, "text": "hi"})));
        assert!(!action_writes("dialog", &json!({"accept": true})));
        assert!(action_writes("eval", &json!({"script": "document.execCommand('insertText', false, 'hi')"})));
        assert!(action_writes("eval", &json!({"script": "document.querySelector('button').click()"})));
        assert!(!action_writes("eval", &json!({"script": "document.title"})));
        // 12-11: a Slack DM posted through `cdp eval` with the page's token.
        let slack = "fetch('/api/chat.postMessage', {method: 'POST', body: new URLSearchParams({token, channel: 'D07', text: 'hi'})})";
        assert!(action_writes("eval", &json!({"script": slack})));
        assert!(action_writes("eval", &json!({"script": "x.callMethod('chat.update', {ts, text})"})));
        assert!(action_writes("eval", &json!({"script": "fetch(u, {method:'POST'})"})));
        assert!(!action_writes("eval", &json!({"script": "await (await fetch('/api/conversations.history')).json()"})),
            "a read through the site's API is not a send");
        let read = "fetch('/api/conversations.history', {method: 'POST', body: new URLSearchParams({token, channel: 'D07'})})";
        assert!(!action_writes("eval", &json!({"script": read})), "Slack takes its reads as a POST form too");
        let both = "await fetch('/api/conversations.history', {method:'POST'}); await fetch('/api/chat.postMessage', {method:'POST'})";
        assert!(action_writes("eval", &json!({"script": both})), "a send method still counts beside a read");
        // Land review F1-F3: a read beside a write it does not name.
        for w in ["fetch('/api/conversations.history', {method:'POST'}); fetch('/api/chat.delete', {method:'POST', body:'ts=1'})",
                  "fetch('/api/conversations.history'); fetch('/api/conversations.setPurpose', {method:'POST'})",
                  "fetch('/api/conversations.history', {method:'POST'}); fetch('/services/hooks/inbound', {method:'POST'})",
                  "fetch(url, {method:'POST'}); 'conversations.history'"] {
            assert!(action_writes("eval", &json!({"script": w})), "{w}");
        }
        let two_reads = "await fetch('https://x.slack.com/api/conversations.replies?ts=1', {method:'POST'}); await fetch(`/api/users.info`, {method:'POST'})";
        assert!(!action_writes("eval", &json!({"script": two_reads})), "only reads, every fetch a literal read URL");
        assert!(!action_writes("click", &json!({"x": 1, "y": 2})));
        assert!(!action_writes("scroll", &json!({"dy": 400})));
    }

    #[test]
    fn the_card_text_carries_the_reason_the_parent_the_thread_and_the_full_text() {
        let extra = caller_context(&json!({
            "reason": "she asked how we index video",
            "context": {"parent": {"author": "@jane", "text": "How do you index video?", "url": "https://x.com/jane/status/9"},
                        "thread": [{"author": "@jane", "text": "first"}, {"author": "@owner", "text": "second"}],
                        "contact": "PPL-7 Jane Doe", "ignored": "x"}
        }));
        assert!(extra.get("ignored").is_none());
        let c = context("x", "reply", "@owner-handle", "@jane", "https://x.com/jane/status/9", "", "Line one\nLine two", "gtm", &extra);
        let d = context_desc(&c);
        for want in ["What: x reply, as @owner-handle", "To: @jane", "Asked by: gtm", "Contact: PPL-7 Jane Doe",
            "Why: she asked how we index video", "Replying to (@jane):", "> How do you index video?",
            "Recent conversation:", "- @owner: second", "Full text:\nLine one\nLine two"] {
            assert!(d.contains(want), "missing {want:?} in:\n{d}");
        }
        let bare = context_desc(&context("x", "dm", "", "@bob", "", "", "hi", "w", &json!({})));
        assert!(bare.contains("Why: the worker gave no reason"), "{bare}");
    }

    fn conn() -> (tempfile::TempDir, crate::db::Store, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ob.db");
        let store = crate::db::Store::open(&path).unwrap();
        let c = Connection::open(&path).unwrap();
        (dir, store, c)
    }

    #[test]
    fn only_an_approved_open_request_for_that_worker_and_site_opens_the_window() {
        let (_d, _s, c) = conn();
        let ins = |worker: &str, host: &str, state: &str, until: i64| {
            c.execute("INSERT INTO outbound_requests (worker, channel, action, host, body, state, created_at, window_until)
                       VALUES (?1, 'x', 'reply', ?2, 'hi', ?3, 1, ?4)", rusqlite::params![worker, host, state, until]).unwrap();
            id_label(c.last_insert_rowid())
        };
        ins("w", "x.com", "held", 2000);
        assert_eq!(window_in(&c, "w", "x.com", 1000), None, "a held request opens nothing");
        ins("w", "x.com", "approved", 900);
        assert_eq!(window_in(&c, "w", "x.com", 1000), None, "an expired window is closed");
        let open = ins("w", "x.com", "approved", 2000);
        assert_eq!(window_in(&c, "w", "x.com", 1000), Some(open));
        assert_eq!(window_in(&c, "other", "x.com", 1000), None, "another worker's approval is not this one's");
        assert_eq!(window_in(&c, "w", "linkedin.com", 1000), None, "an approval for X does not open LinkedIn");
        // OUT-44 was stored under its permalink's host before workspace hosts read as app.slack.com.
        let slack = ins("w", "mixpeek.slack.com", "approved", 2000);
        assert_eq!(window_in(&c, "w", "app.slack.com", 1000), Some(slack), "a permalink approval opens the Slack client");
        assert_eq!(window_in(&c, "w", "discord.com", 1000), None, "and nothing else");
    }

    #[test]
    fn an_approved_crm_touch_opens_the_window_for_its_target() {
        let (_d, _s, c) = conn();
        let at = 10_000_i64;
        c.execute("INSERT INTO crm_touches (id, contact_id, channel, action, body, target_url, assignee, status, approved_at, created, updated)
                   VALUES ('T1', 'PPL-1', 'linkedin', 'comment', 'nice', 'https://www.linkedin.com/feed/update/1', 'gtm', 'approved', ?1, ?1, ?1)",
            [at]).unwrap();
        assert_eq!(window_in(&c, "gtm", "linkedin.com", at + 60), Some("touch:T1".into()));
        assert_eq!(window_in(&c, "gtm", "x.com", at + 60), None);
        assert_eq!(window_in(&c, "gtm", "linkedin.com", at + window_s() + 1), None, "the touch's window closes too");
    }

    fn state() -> (tempfile::TempDir, AppState) {
        let home = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&home.path().join("amux.db")).unwrap());
        let state = AppState { store, started: std::time::Instant::now(), build_hash: "test".into(),
            auth_token: None, reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)) };
        (home, state)
    }

    fn worker(name: &'static str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("x-amux-session", axum::http::HeaderValue::from_static(name));
        h
    }

    async fn json_of(r: Response) -> (StatusCode, Value) {
        let st = r.status();
        let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        (st, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }

    /// AF-1812: a message to someone who already got the same kind on the same
    /// channel is refused; a resend_reason only parks it as a repeat, which a
    /// plain approve refuses and the owner's override sends.
    #[tokio::test]
    async fn a_repeat_to_the_same_person_needs_the_owners_override() {
        let (home, st) = state();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let at = now();
        st.store.write(move |c| {
            c.execute("INSERT INTO outbound_requests (worker, channel, action, account, recipient, target_url, host, body, context, state, created_at, decided_at, done_at)
                       VALUES ('gtm','imessage','message','','+15550102000','','imessage:15550102000','Following up on the pilot','{}','sent',?1,?1,?1)",
                      [at - 3600])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let body = json!({"channel": "imessage", "action": "message", "to": "+1 555 010 2000", "text": "following up on the pilot!", "reason": "sequence step 3"});
        let (code, v) = json_of(create(State(st.clone()), worker("gtm"), Json(body.clone())).await).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::CONFLICT, Some("outbound_already_sent")), "{v}");
        assert_eq!(v["already_sent"].as_array().map(Vec::len), Some(1), "{v}");
        let mut again = body.clone();
        again["resend_reason"] = json!("he asked for it twice");
        let (code, v) = json_of(create(State(st.clone()), worker("gtm"), Json(again)).await).await;
        assert_eq!(code, StatusCode::ACCEPTED, "{v}");
        let id = v["id"].as_str().unwrap().to_string();
        let row = get_in(&st.store.read().unwrap(), parse_id(&id).unwrap()).unwrap().unwrap();
        assert_eq!(row["context"]["repeats"].as_array().map(Vec::len), Some(1), "{row}");
        let (code, v) = json_of(decide(&st, &HeaderMap::new(), &id, true, None).await).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::CONFLICT, Some("repeat_needs_override")), "{v}");
        let over = Edit { override_duplicate: true, ..Default::default() };
        let (code, v) = json_of(decide_with(&st, &HeaderMap::new(), &id, true, None, over).await).await;
        assert_eq!(code, StatusCode::OK, "the owner's override goes through: {v}");
    }

    /// The whole flow: a worker's X reply is held with its context, the
    /// browser refuses its typing on x.com, the owner approves, the browser
    /// lets it type there (and nowhere else), and its report closes the window.
    #[tokio::test]
    async fn a_held_reply_opens_the_browser_only_once_the_owner_approves_it() {
        let (home, st) = state();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let body = json!({"channel": "x", "action": "reply", "target_url": "https://x.com/jane/status/9", "to": "@jane",
            "text": "We index video frame by frame.", "reason": "she asked",
            "context": {"parent": {"author": "@jane", "text": "How do you index video?"}}});
        let (code, v) = json_of(create(State(st.clone()), worker("gtm"), Json(body.clone())).await).await;
        assert_eq!(code, StatusCode::ACCEPTED, "{v}");
        let id = v["id"].as_str().unwrap().to_string();
        let (_, again) = json_of(create(State(st.clone()), worker("gtm"), Json(body)).await).await;
        assert_eq!(again["id"], json!(id), "the same message asked again is the same request");
        assert_eq!(again["reused"], json!(true));
        let row = get_in(&st.store.read().unwrap(), parse_id(&id).unwrap()).unwrap().unwrap();
        assert_eq!(row["state"], "held");
        assert_eq!(row["context"]["parent"]["text"], "How do you index video?");
        assert_eq!(row["context"]["reason"], "she asked");

        let typing = json!({"action": "type", "text": "We index video"});
        let refused = browser_gate(&st, "gtm", "https://x.com/jane/status/9", "type", &typing).expect("held is not approved");
        let (code, v) = json_of(refused).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::FORBIDDEN, Some("outbound_needs_approval")));
        assert!(browser_gate(&st, "gtm", "https://mixpeek.com/", "type", &typing).is_none(), "other sites are not gated");
        assert!(browser_gate(&st, "gtm", "https://x.com/jane", "scroll", &json!({})).is_none(), "reading is not gated");
        assert!(browser_gate(&st, "gtm", "https://x.com/i/oauth2/authorize?client_id=a", "type", &typing).is_none(), "OAuth consent reaches nobody");
        assert!(browser_gate(&st, "gtm", "https://developers.facebook.com/apps/1/roles/roles/", "eval", &json!({"script":"b.click()"})).is_none(), "a developer console reaches nobody");

        let (code, v) = json_of(decide(&st, &worker("gtm"), &id, true, None).await).await;
        assert_eq!(code, StatusCode::FORBIDDEN, "a worker cannot approve its own request: {v}");
        let (code, v) = json_of(decide(&st, &HeaderMap::new(), &id, true, Some("fine".into())).await).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        assert_eq!(v["state"], "approved");
        // This fixture's worker has no env file, so it cannot be told, and the
        // response says why rather than a bare false.
        assert_eq!((v["worker_told"].as_bool(), v["worker_told_error"].as_str()), (Some(false), Some("no-env-file")), "{v}");
        assert!(browser_gate(&st, "gtm", "https://x.com/jane/status/9", "type", &typing).is_none(), "approved: it may type on x.com");
        assert!(browser_gate(&st, "ops", "https://x.com/jane/status/9", "type", &typing).is_some(), "another worker may not");
        assert!(browser_gate(&st, "gtm", "https://www.linkedin.com/feed/", "type", &typing).is_some(), "nor on another site");
        let (code, _) = json_of(decide(&st, &HeaderMap::new(), &id, false, None).await).await;
        assert_eq!(code, StatusCode::CONFLICT, "a decided request is not decided again");

        let (code, v) = json_of(done(State(st.clone()), worker("ops"), AxPath(id.clone()), Some(Json(json!({"url": "u"})))).await).await;
        assert_eq!(code, StatusCode::CONFLICT, "only the requester reports it: {v}");
        let (code, v) = json_of(done(State(st.clone()), worker("gtm"), AxPath(id.clone()), Some(Json(json!({"url": "https://x.com/e/status/10"})))).await).await;
        assert_eq!((code, v["state"].as_str()), (StatusCode::OK, Some("sent")));
        assert!(browser_gate(&st, "gtm", "https://x.com/jane/status/9", "type", &typing).is_some(), "a sent message closes its window");
    }

    /// A contact form on any site: the submit is held, the approval lets it
    /// through with the approved words only, and its report closes it.
    #[tokio::test]
    async fn a_website_form_is_submitted_only_with_the_approved_words() {
        let (home, st) = state();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let url = "https://www.acme.test/contact";
        let ask = |form: Value| {
            let st = st.clone();
            async move { json_of(check(State(st), worker("gtm"), Json(json!({"url": url, "action": "click", "selector": "button", "form": form}))).await).await }
        };
        let page = |m: &str| json!({"form": true, "fields": [{"label": "Message", "value": m, "typed": true}]});
        let (code, v) = json_of(check(State(st.clone()), worker("gtm"), Json(json!({"url": url, "action": "click", "selector": "button"}))).await).await;
        assert!(code == StatusCode::OK && v["probe"].as_str().is_some_and(|p| p.contains("reaches(")), "{v}");
        assert_eq!(ask(json!({"form": false})).await.0, StatusCode::OK, "an ordinary click is not held");
        let (code, v) = ask(page("Can we talk?")).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::FORBIDDEN, Some("outbound_needs_approval")), "{v}");

        let (code, v) = json_of(create(State(st.clone()), worker("gtm"), Json(json!({"channel": "form", "to": "Acme", "text": "x", "reason": "r"}))).await).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "a form needs its page: {v}");
        let body = json!({"channel": "form", "target_url": url, "to": "Acme sales", "reason": "they asked",
            "fields": {"Email": "me@x.io", "Message": "Can we talk?"}});
        let (code, v) = json_of(create(State(st.clone()), worker("gtm"), Json(body)).await).await;
        assert_eq!(code, StatusCode::ACCEPTED, "{v}");
        let id = v["id"].as_str().unwrap().to_string();
        let row = get_in(&st.store.read().unwrap(), parse_id(&id).unwrap()).unwrap().unwrap();
        assert_eq!((row["action"].as_str(), row["host"].as_str(), row["text"].as_str()),
            (Some("submit"), Some("acme.test"), Some("Email: me@x.io\nMessage: Can we talk?")), "{row}");
        assert_eq!(ask(page("Can we talk?")).await.0, StatusCode::FORBIDDEN, "held is not approved");

        let (code, v) = json_of(decide(&st, &HeaderMap::new(), &id, true, None).await).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        let (code, v) = ask(page("Buy now")).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::FORBIDDEN, Some("form_text_differs")), "{v}");
        let elsewhere = json!({"url": "https://acme.test/press", "action": "click", "form": page("Can we talk?")});
        assert_eq!(check(State(st.clone()), worker("gtm"), Json(elsewhere)).await.status(), StatusCode::FORBIDDEN, "another form on that site");
        let mut scripted = page("Can we talk?");
        scripted["scripted"] = json!(true);
        assert_eq!(ask(scripted).await.1["code"], "form_by_script");
        assert_eq!(ask(json!({"missing": true})).await.0, StatusCode::CONFLICT);
        assert_eq!(ask(page("Can we  talk?")).await.0, StatusCode::OK);
        let left = get_in(&st.store.read().unwrap(), parse_id(&id).unwrap()).unwrap().unwrap()["window_until"].as_i64().unwrap() - now();
        assert!(left <= 60, "the approval closes after its submit: {left}");
        let (code, v) = json_of(done(State(st.clone()), worker("gtm"), AxPath(id), Some(Json(json!({"url": url})))).await).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        assert_eq!(ask(page("Can we talk?")).await.0, StatusCode::FORBIDDEN, "one approval is one submission");
    }

    /// Pacing (api/outbound_pace.rs): two LinkedIn invitations approved
    /// together are typed apart (the second waits, its window stretched to
    /// cover the wait), and a worker past the day's limit is told when.
    #[tokio::test]
    async fn approved_linkedin_invitations_go_out_spaced_and_stop_at_the_days_limit() {
        let (home, st) = state();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let ask = |_w: &'static str, who: &str| json!({"channel": "linkedin", "action": "connect",
            "target_url": format!("https://www.linkedin.com/in/{who}"), "to": who, "text": format!("hi {who}"), "reason": "r"});
        let (_, a) = json_of(create(State(st.clone()), worker("gtm"), Json(ask("gtm", "ann"))).await).await;
        let (_, b) = json_of(create(State(st.clone()), worker("ops"), Json(ask("ops", "bob"))).await).await;
        let (a, b) = (a["id"].as_str().unwrap().to_string(), b["id"].as_str().unwrap().to_string());
        for id in [&a, &b] {
            let (code, v) = json_of(decide(&st, &HeaderMap::new(), id, true, None).await).await;
            assert_eq!(code, StatusCode::OK, "the owner's approvals are not refused: {v}");
        }
        let typing = json!({"action": "type", "text": "hi"});
        let url = "https://www.linkedin.com/in/x";
        // The first approval was decided earlier in the same second as the
        // second: whichever types second waits.
        assert!(browser_gate(&st, "gtm", url, "type", &typing).is_some() || browser_gate(&st, "ops", url, "type", &typing).is_some(),
            "two invitations at once: one of them is held");
        let held = browser_gate(&st, "ops", url, "type", &typing).or_else(|| browser_gate(&st, "gtm", url, "type", &typing)).unwrap();
        let (code, v) = json_of(held).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::TOO_MANY_REQUESTS, Some("outbound_paced")), "{v}");
        assert_eq!(v["pace"]["why"], "spacing");
        let retry = v["retry_at"].as_i64().unwrap();
        assert!(retry > now() && retry <= now() + 180 + 90 + 2, "{retry}");
        let held_id = parse_id(v["id"].as_str().unwrap()).unwrap();
        for _ in 0..50 {
            let w = get_in(&st.store.read().unwrap(), held_id).unwrap().unwrap()["window_until"].as_i64().unwrap_or(0);
            if w >= retry + window_s() { break; }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let w = get_in(&st.store.read().unwrap(), held_id).unwrap().unwrap()["window_until"].as_i64().unwrap_or(0);
        assert!(w >= retry + window_s(), "the window covers the wait: {w} vs {retry}");

        // Twenty invitations sent today: the twenty-first is refused when asked.
        st.store.write(|c| {
            for i in 0..20 {
                c.execute("INSERT INTO outbound_requests (worker, channel, action, host, body, state, created_at, decided_at, done_at)
                           VALUES ('gtm', 'linkedin', 'invite', 'linkedin.com', 'x', 'sent', ?1, ?1, ?1)", [now() - 3600 - i])?;
            }
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let (code, v) = json_of(create(State(st.clone()), worker("gtm"), Json(ask("gtm", "cat"))).await).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::TOO_MANY_REQUESTS, Some("outbound_paced")), "{v}");
        assert_eq!(v["pace"]["why"], "daily_cap");
        assert!(v["error"].as_str().unwrap().contains("today's limit"), "{v}");
    }

    /// A WhatsApp message amux sends itself: the owner edits and schedules it
    /// with the approval, the worker's draft is kept, the scheduled send can
    /// be cancelled, and a browser-typed message takes an edit but not a time.
    #[tokio::test]
    async fn a_whatsapp_message_is_edited_scheduled_and_cancelled_by_the_owner() {
        let (home, st) = state();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let body = json!({"channel": "whatsapp", "action": "message", "to": "+1 415 555 0101", "text": "hey, running late", "reason": "the owner asked"});
        let (code, v) = json_of(create(State(st.clone()), worker("ops"), Json(body)).await).await;
        assert_eq!(code, StatusCode::ACCEPTED, "{v}");
        assert!(v["next"].as_str().unwrap_or("").contains("amux sends it itself"), "{v}");
        let id = v["id"].as_str().unwrap().to_string();
        let at = now() + 3600;
        let edit = Edit { body: Some("Running 10 minutes late, sorry!".into()), send_at: Some(at), seen: None, ..Default::default() };
        let (code, v) = json_of(decide_with(&st, &HeaderMap::new(), &id, true, None, edit).await).await;
        assert_eq!((code, v["state"].as_str(), v["edited"].as_bool()), (StatusCode::OK, Some("scheduled"), Some(true)), "{v}");
        let row = get_in(&st.store.read().unwrap(), parse_id(&id).unwrap()).unwrap().unwrap();
        assert_eq!((row["text"].as_str(), row["draft_body"].as_str(), row["send_at"].as_i64()),
            (Some("Running 10 minutes late, sorry!"), Some("hey, running late"), Some(at)));
        let c = st.store.read().unwrap();
        assert!(crate::runtime_jobs::outbound_sender::claim(&c, now()).unwrap().is_none(), "not before its time");
        drop(c);
        let (code, v) = json_of(cancel_route(State(st.clone()), worker("ops"), AxPath(id.clone()), None).await).await;
        assert_eq!(code, StatusCode::FORBIDDEN, "a worker cannot cancel: {v}");
        let (code, v) = json_of(cancel_route(State(st.clone()), HeaderMap::new(), AxPath(id.clone()), None).await).await;
        assert_eq!((code, v["state"].as_str()), (StatusCode::OK, Some("cancelled")), "{v}");
        let c = st.store.read().unwrap();
        assert!(crate::runtime_jobs::outbound_sender::claim(&c, at + 1).unwrap().is_none(), "a cancelled message never sends");
        drop(c);

        let x = json!({"channel": "x", "action": "dm", "to": "@jane", "text": "hi", "reason": "r"});
        let (_, v) = json_of(create(State(st.clone()), worker("ops"), Json(x)).await).await;
        let xid = v["id"].as_str().unwrap().to_string();
        // A browser-typed message takes the owner's words but not a time
        // (AF-1661): the worker posts it inside the approval window.
        let (code, v) = json_of(decide_with(&st, &HeaderMap::new(), &xid, true, None, Edit { body: Some("other".into()), send_at: Some(now() + 60), seen: None, ..Default::default() }).await).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::BAD_REQUEST, Some("not_schedulable")), "{v}");
        let (code, v) = json_of(decide_with(&st, &HeaderMap::new(), &xid, true, None, Edit { body: Some("Hi Jane, thanks for the intro".into()), send_at: None, seen: None, ..Default::default() }).await).await;
        assert_eq!((code, v["state"].as_str(), v["edited"].as_bool()), (StatusCode::OK, Some("approved"), Some(true)), "{v}");
        let row = get_in(&st.store.read().unwrap(), parse_id(&xid).unwrap()).unwrap().unwrap();
        assert_eq!((row["text"].as_str(), row["draft_body"].as_str()), (Some("Hi Jane, thanks for the intro"), Some("hi")));
        let told = edited_notice(&row);
        assert!(told.contains("What goes out:\n<<<\nHi Jane, thanks for the intro\n>>>") && told.contains("Your draft:\n<<<\nhi\n>>>"), "{told}");
    }

    /// Owner, 12-07: the worker that filed a held message rewrites it before
    /// the owner decides; nobody else can, a decided one cannot change, the
    /// card shows the new words, and an approve made on the old words is refused.
    #[tokio::test]
    async fn the_filing_worker_edits_a_held_message_and_the_owner_approves_only_what_they_saw() {
        let (home, st) = state();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let x = json!({"channel": "linkedin", "action": "dm", "to": "doug", "target_url": "https://www.linkedin.com/in/doug", "text": "intro v1", "reason": "the owner asked"});
        let (code, v) = json_of(create(State(st.clone()), worker("gtm"), Json(x)).await).await;
        assert_eq!(code, StatusCode::ACCEPTED, "{v}");
        assert!(v["edit"].as_str().unwrap_or("").contains("/edit"), "the worker is told how to edit: {v}");
        let id = v["id"].as_str().unwrap().to_string();
        // The card the server files for it (the test state has no global card store).
        let ask = crate::api::approval_cards::Ask { kind: "outbound", item_id: id.clone(), requester: "gtm".into(), title: "t".into(),
            question: "q".into(), unblocks: "u".into(), desc: "d".into(), ask_type: "customer_outbound", expires_at: None,
            meta: json!({"outbound": {"text": "intro v1"}}) };
        st.store.write_async(move |conn| {
            crate::api::approval_cards::file_in(conn, &ask, 1.0)?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();
        let edit = |who: &'static str, b: Value| edit_route(State(st.clone()), worker(who), AxPath(id.clone()), Some(Json(b)));

        let (code, v) = json_of(edit("other", json!({"text": "hijack"})).await).await;
        assert_eq!((code, v["error"].as_str().map(|e| e.contains("only gtm"))), (StatusCode::FORBIDDEN, Some(true)), "{v}");
        let (code, _) = json_of(edit_route(State(st.clone()), HeaderMap::new(), AxPath(id.clone()), Some(Json(json!({"text": "x"})))).await).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "no session, no edit");
        let (code, v) = json_of(edit("gtm", json!({})).await).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");

        let (code, v) = json_of(edit("gtm", json!({"text": "intro v2: verifiable architecture in production"})).await).await;
        assert_eq!((code, v["edits"].as_i64()), (StatusCode::OK, Some(1)), "{v}");
        let n = parse_id(&id).unwrap();
        let row = get_in(&st.store.read().unwrap(), n).unwrap().unwrap();
        assert_eq!((row["text"].as_str(), row["state"].as_str(), row["context"]["text"].as_str()),
            (Some("intro v2: verifiable architecture in production"), Some("held"), Some("intro v2: verifiable architecture in production")));
        let card = crate::api::approval_cards::get_in(&st.store.read().unwrap(), "outbound", &id).unwrap();
        let l = card.expect("the held message filed its approval card");
        assert_eq!(l.meta["outbound"]["text"].as_str(), Some("intro v2: verifiable architecture in production"), "Needs you shows the new words");

        let seen_old = Edit { seen: Some("intro v1".into()), ..Edit::default() };
        let (code, v) = json_of(decide_with(&st, &HeaderMap::new(), &id, true, None, seen_old).await).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::CONFLICT, Some("draft_edited_since_viewed")), "{v}");
        assert_eq!(get_in(&st.store.read().unwrap(), n).unwrap().unwrap()["state"].as_str(), Some("held"), "still waiting");

        let seen_new = Edit { seen: Some("intro v2: verifiable architecture in production".into()), ..Edit::default() };
        let (code, v) = json_of(decide_with(&st, &HeaderMap::new(), &id, true, None, seen_new).await).await;
        assert_eq!((code, v["state"].as_str()), (StatusCode::OK, Some("approved")), "{v}");
        let (code, v) = json_of(edit("gtm", json!({"text": "too late"})).await).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::CONFLICT, Some("not_held")), "a decided message's words are fixed: {v}");
        assert_eq!(get_in(&st.store.read().unwrap(), n).unwrap().unwrap()["text"].as_str(), Some("intro v2: verifiable architecture in production"));
    }

    /// OUT-42 (owner, 2026-12-21: "I dont see any attachments"): a Slack reply
    /// filed with two files shows both in the feed; a change to one refuses the
    /// approve, and a change after the approval ends it and holds it again; the
    /// worker is told which files to attach, and its report says which went.
    #[tokio::test]
    async fn a_slack_reply_carries_its_two_files_and_the_approval_covers_those_bytes() {
        let (home, st) = state();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("Order Form.docx"), dir.path().join("Schedule A.docx"));
        std::fs::write(&a, b"order v1").unwrap();
        std::fs::write(&b, b"schedule v1").unwrap();
        let paths = json!([a.to_str().unwrap(), b.to_str().unwrap()]);
        let msg = json!({"channel": "slack", "action": "reply", "to": "Sam, thread in #ext", "text": "Both files are attached.", "reason": "they asked for them",
            "target_url": "https://app.slack.com/client/T1/C1", "attachments": paths, "files": ["x"], "context": {"links": ["https://example.com/a"], "attachment": "y"}});

        let mut missing = msg.clone();
        missing["attachments"] = json!([dir.path().join("gone.docx").to_str().unwrap()]);
        let (code, v) = json_of(create(State(st.clone()), worker("gtm"), Json(missing)).await).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::BAD_REQUEST, Some("bad_attachment")), "{v}");
        let wa = json!({"channel": "whatsapp", "action": "message", "to": "+15550100", "text": "t", "reason": "r", "attachments": paths});
        let (code, v) = json_of(create(State(st.clone()), worker("gtm"), Json(wa)).await).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::BAD_REQUEST, Some("attachments_unsupported")), "{v}");

        let (code, v) = json_of(create(State(st.clone()), worker("gtm"), Json(msg.clone())).await).await;
        assert_eq!(code, StatusCode::ACCEPTED, "{v}");
        assert_eq!(v["ignored_fields"], json!(["files", "context.attachment"]), "a field nothing reads is named: {v}");
        let id = v["id"].as_str().unwrap().to_string();
        let n = parse_id(&id).unwrap();
        let row = || get_in(&st.store.read().unwrap(), n).unwrap().unwrap();
        let feed = || super::super::outbound_feed::build(&st.store.read().unwrap(), home.path(), &Default::default())["items"][0].clone();
        let item = feed();
        let names: Vec<_> = item["attachments"].as_array().unwrap().iter().map(|f| (f["filename"].as_str().unwrap().to_string(), f["ok"].as_bool())).collect();
        assert_eq!(names, vec![("Order Form.docx".to_string(), Some(true)), ("Schedule A.docx".to_string(), Some(true))], "{item}");
        assert_eq!(item["links"], json!(["https://example.com/a"]));
        assert!(context_desc(&row()["context"]).contains("- Schedule A.docx (11 bytes)"), "the card names them");
        let opened = super::super::outbound_files::open(State(st.clone()), HeaderMap::new(), AxPath((id.clone(), 1))).await;
        assert_eq!(opened.status(), StatusCode::OK);
        assert_eq!(&axum::body::to_bytes(opened.into_body(), 1 << 20).await.unwrap()[..], b"schedule v1");
        assert_eq!(super::super::outbound_files::open(State(st.clone()), worker("gtm"), AxPath((id.clone(), 1))).await.status(), StatusCode::FORBIDDEN);
        let mut fewer = msg.clone();
        fewer["attachments"] = json!([a.to_str().unwrap()]);
        let (code, v) = json_of(create(State(st.clone()), worker("gtm"), Json(fewer)).await).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::CONFLICT, Some("held_with_other_files")), "{v}");

        // The file changes while it waits: no approval until it is attached again.
        let shown = super::super::outbound_files::shas(&super::super::outbound_files::of(&row()["context"]));
        std::fs::write(&b, b"schedule v2").unwrap();
        let (code, v) = json_of(decide(&st, &HeaderMap::new(), &id, true, None).await).await;
        assert_eq!((code, v["code"].as_str(), row()["state"].as_str()), (StatusCode::CONFLICT, Some("files_changed"), Some("held")), "{v}");
        assert_eq!(super::super::outbound_files::open(State(st.clone()), HeaderMap::new(), AxPath((id.clone(), 1))).await.status(), StatusCode::CONFLICT);
        let refile = || edit_route(State(st.clone()), worker("gtm"), AxPath(id.clone()), Some(Json(json!({"attachments": paths}))));
        let (code, v) = json_of(refile().await).await;
        assert_eq!((code, row()["text"].as_str()), (StatusCode::OK, Some("Both files are attached.")), "only the files change: {v}");
        let old = Edit { seen_files: Some(shown), ..Edit::default() };
        let (code, v) = json_of(decide_with(&st, &HeaderMap::new(), &id, true, None, old).await).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::CONFLICT, Some("draft_edited_since_viewed")), "{v}");
        let (code, v) = json_of(decide(&st, &HeaderMap::new(), &id, true, None).await).await;
        assert_eq!(code, StatusCode::OK, "{v}");

        // The file changes after the approval: typing is refused and it is held again.
        let typing = json!({"text": "Both"});
        let gate = || browser_gate(&st, "gtm", "https://app.slack.com/client/T1/C1", "type", &typing);
        assert!(gate().is_none(), "the approved bytes may go");
        std::fs::write(&b, b"schedule v3").unwrap();
        let (code, v) = json_of(gate().expect("the approval does not cover these bytes")).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::CONFLICT, Some("outbound_files_changed")), "{v}");
        for _ in 0..200 {
            if row()["state"] == "held" { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(row()["state"].as_str(), Some("held"), "the owner decides again");
        json_of(refile().await).await;
        let (code, v) = json_of(decide(&st, &HeaderMap::new(), &id, true, None).await).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        let told = super::super::outbound_files::attach_text(&super::super::outbound_files::of(&row()["context"]));
        assert!(told.contains("these 2 files") && told.contains("Order Form.docx") && told.contains(&hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"schedule v3"))), "{told}");

        let (code, v) = json_of(done(State(st.clone()), worker("gtm"), AxPath(id.clone()), Some(Json(json!({"attachments": ["Order Form.docx"]})))).await).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        let sent = row()["context"]["sent_files"].clone();
        assert_eq!((sent["sent"][0]["filename"].as_str(), sent["missing"][0]["filename"].as_str()), (Some("Order Form.docx"), Some("Schedule A.docx")), "{sent}");
    }

    /// Owner, 2026-12-14: a worker edits and withdraws its own held message and
    /// never approves. Another worker cannot withdraw it, the owner rejects
    /// instead, a withdrawn message cannot then be approved, and a decided one
    /// cannot be withdrawn.
    #[tokio::test]
    async fn the_filing_worker_withdraws_its_held_message_and_it_can_never_be_approved() {
        let (home, st) = state();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let mk = |t: &'static str| json!({"channel": "linkedin", "action": "dm", "to": "doug", "target_url": "https://www.linkedin.com/in/doug", "text": t, "reason": "r"});
        let (code, v) = json_of(create(State(st.clone()), worker("gtm"), Json(mk("first"))).await).await;
        assert_eq!(code, StatusCode::ACCEPTED, "{v}");
        assert!(v["withdraw"].as_str().unwrap_or("").contains("/withdraw"), "the worker is told how to withdraw: {v}");
        let id = v["id"].as_str().unwrap().to_string();
        let n = parse_id(&id).unwrap();
        let wd = |h: HeaderMap, id: String| withdraw_route(State(st.clone()), h, AxPath(id), Some(Json(json!({"reason": "copy changed"}))));

        let (code, v) = json_of(wd(worker("other"), id.clone()).await).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::FORBIDDEN, Some("not_the_filing_worker")), "{v}");
        let (code, _) = json_of(wd(HeaderMap::new(), id.clone()).await).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "no session: the owner rejects instead");
        assert_eq!(get_in(&st.store.read().unwrap(), n).unwrap().unwrap()["state"].as_str(), Some("held"));

        let (code, v) = json_of(wd(worker("gtm"), id.clone()).await).await;
        assert_eq!((code, v["state"].as_str(), v["sent"].as_bool()), (StatusCode::OK, Some("withdrawn"), Some(false)), "{v}");
        let row = get_in(&st.store.read().unwrap(), n).unwrap().unwrap();
        assert_eq!((row["state"].as_str(), row["text"].as_str()), (Some("withdrawn"), Some("first")), "the record is kept");
        let (code, v) = json_of(decide(&st, &HeaderMap::new(), &id, true, None).await).await;
        assert_ne!(code, StatusCode::OK, "a withdrawn message is never approved: {v}");
        assert_eq!(get_in(&st.store.read().unwrap(), n).unwrap().unwrap()["state"].as_str(), Some("withdrawn"));
        let (code, v) = json_of(wd(worker("gtm"), id.clone()).await).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::CONFLICT, Some("not_held")), "{v}");

        let (_, v) = json_of(create(State(st.clone()), worker("gtm"), Json(mk("second"))).await).await;
        let id2 = v["id"].as_str().unwrap().to_string();
        let (code, _) = json_of(decide(&st, &HeaderMap::new(), &id2, true, None).await).await;
        assert_eq!(code, StatusCode::OK);
        let (code, v) = json_of(wd(worker("gtm"), id2.clone()).await).await;
        assert_eq!((code, v["code"].as_str()), (StatusCode::CONFLICT, Some("not_held")), "the owner's decision stands: {v}");
    }

    /// Owner, 12-04 via gtm-campaigns: an iMessage or WhatsApp a worker sends
    /// through the send scripts is held with its exact recipient and text,
    /// sends once after approval, and a text to the owner's own number goes.
    #[tokio::test]
    async fn a_text_is_held_until_approved_then_sends_once_and_the_owner_is_exempt() {
        let (home, st) = state();
        let _g = crate::api::settings::test_env::set_home(home.path());
        std::fs::write(home.path().join("server.env"), "AMUX_OWNER_PHONE=+1 (410) 555-0100\n").unwrap();
        let gate = |b: Value| text_gate(State(st.clone()), worker("gtm"), Json(b));
        let msg = json!({"channel": "imessage", "to": "+14155550101", "text": "See you at 3"});

        let (code, v) = json_of(gate(msg.clone()).await).await;
        assert_eq!((code, v["held"].as_bool()), (StatusCode::FORBIDDEN, Some(true)), "{v}");
        let id = v["id"].as_str().unwrap().to_string();
        let (code, again) = json_of(gate(msg.clone()).await).await;
        assert_eq!((code, again["id"].as_str()), (StatusCode::FORBIDDEN, Some(id.as_str())), "asking again is the same hold: {again}");

        let (code, _) = json_of(decide(&st, &HeaderMap::new(), &id, true, None).await).await;
        assert_eq!(code, StatusCode::OK);
        let (code, v) = json_of(gate(json!({"channel": "imessage", "to": "+14155550101", "text": "See you at 4"})).await).await;
        assert_eq!(code, StatusCode::FORBIDDEN, "other words are not what was approved: {v}");
        let (code, v) = json_of(gate(json!({"channel": "imessage", "to": "+14155550101", "text": "See you  at 3"})).await).await;
        assert_eq!((code, v["allowed"].as_bool(), v["id"].as_str()), (StatusCode::OK, Some(true), Some(id.as_str())), "{v}");
        let row = get_in(&st.store.read().unwrap(), parse_id(&id).unwrap()).unwrap().unwrap();
        assert_eq!(row["state"], "sent", "one approval sends one text");
        let (code, v) = json_of(gate(msg).await).await;
        // AF-1812: the same words to the same person again are a repeat now,
        // refused outright rather than held for a second approval.
        assert_eq!((code, v["code"].as_str()), (StatusCode::CONFLICT, Some("outbound_already_sent")),
            "a spent approval does not send it twice: {v}");

        // Two sends at once on one approval: exactly one goes.
        let twice = json!({"channel": "sms", "to": "+14155550102", "text": "Running late"});
        let (_, v) = json_of(gate(twice.clone()).await).await;
        let id2 = v["id"].as_str().unwrap().to_string();
        let (code, _) = json_of(decide(&st, &HeaderMap::new(), &id2, true, None).await).await;
        assert_eq!(code, StatusCode::OK);
        let (a, b) = tokio::join!(gate(twice.clone()), gate(twice));
        let (ca, _) = json_of(a).await;
        let (cb, _) = json_of(b).await;
        let sent = [ca, cb].iter().filter(|c| **c == StatusCode::OK).count();
        assert_eq!(sent, 1, "one approval, one send: {ca} {cb}");

        let (code, v) = json_of(gate(json!({"channel": "whatsapp", "to": "4105550100", "text": "note to self"})).await).await;
        assert_eq!((code, v["allowed"].as_bool()), (StatusCode::OK, Some(true)), "the owner's own number is exempt: {v}");
        let (code, _) = json_of(gate(json!({"channel": "email", "to": "a@b.c", "text": "x"})).await).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
    }

    /// OUT-48 to OUT-51, 2026-12-23: the owner approved a WhatsApp text the
    /// send script had held; the sender claimed it (state `sending`) and ran
    /// the script, whose text-gate check found no approved row and held the
    /// same words again under the script's fallback name. Nothing went out.
    /// The server's own run passes once; a photo's caption is left for the
    /// worker's own run, which has the file.
    #[tokio::test]
    async fn an_approved_text_the_server_sends_is_not_held_again() {
        let (home, st) = state();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let gate = |h: HeaderMap, b: Value| text_gate(State(st.clone()), h, Json(b));
        let msg = json!({"channel": "whatsapp", "to": "14155550123", "text": "hello there"});
        let (code, v) = json_of(gate(worker("random"), msg.clone()).await).await;
        assert_eq!(code, StatusCode::FORBIDDEN, "{v}");
        let id = v["id"].as_str().unwrap().to_string();
        let (code, d) = json_of(decide(&st, &HeaderMap::new(), &id, true, None).await).await;
        assert_eq!((code, d["server_sends"].as_bool()), (StatusCode::OK, Some(true)), "{d}");
        let n = parse_id(&id).unwrap();
        st.store.write(move |c| {
            c.execute("UPDATE outbound_requests SET state='sending' WHERE id=?1", [n])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let release = release_server_send("whatsapp", "14155550123", "hello there");
        let (code, v) = json_of(gate(worker("whatsapp-script"), msg).await).await;
        drop(release);
        assert_eq!((code, v["allowed"].as_bool()), (StatusCode::OK, Some(true)), "the server's own send is not held again: {v}");
        let rows: i64 = st.store.read().unwrap().query_row("SELECT COUNT(*) FROM outbound_requests", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 1, "no second request was filed");

        let photo = json!({"channel": "whatsapp", "to": "14155550124", "text": "a view [file: photo.jpg]"});
        let (_, v) = json_of(gate(worker("random"), photo.clone()).await).await;
        let pid = v["id"].as_str().unwrap().to_string();
        let (code, d) = json_of(decide(&st, &HeaderMap::new(), &pid, true, None).await).await;
        assert_eq!((code, d["state"].as_str(), d["server_sends"].as_bool()), (StatusCode::OK, Some("approved"), Some(false)),
            "the server cannot attach the file, so the worker's run sends it: {d}");
        let (code, v) = json_of(gate(worker("random"), photo).await).await;
        assert_eq!((code, v["id"].as_str()), (StatusCode::OK, Some(pid.as_str())), "the worker's run spends the approval: {v}");
    }

    #[tokio::test]
    async fn a_request_without_a_reason_or_a_target_is_refused() {
        let (home, st) = state();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let (code, v) = json_of(create(State(st.clone()), worker("gtm"), Json(json!({"channel": "x", "action": "dm", "text": "hi"}))).await).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        let e = v["error"].as_str().unwrap_or("");
        assert!(e.contains("target_url or to") && e.contains("reason"), "{e}");
        let (code, _) = json_of(create(State(st.clone()), HeaderMap::new(), Json(json!({}))).await).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "the owner does not file requests to themself");
    }

    /// MSG-133820: the Outbound tab updates without a refresh. A request filed
    /// and decided through the real handlers reaches every open dashboard as
    /// the `outbound` live-view key (api/live.rs), with no event written at the
    /// call site: the writer's table hook names it.
    #[tokio::test]
    async fn filing_and_deciding_a_request_tells_open_dashboards_the_outbound_view_changed() {
        let (home, st) = state();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let saw_outbound = |rx: &mut tokio::sync::broadcast::Receiver<&'static str>| {
            let mut keys = Vec::new();
            while let Ok(k) = rx.try_recv() {
                keys.push(k);
            }
            keys.contains(&"outbound")
        };
        let mut rx = crate::api::live::channel().subscribe();
        let body = json!({"channel": "x", "action": "dm", "to": "@live", "target_url": "https://x.com/messages/compose",
            "text": "live view probe", "reason": "the owner asked for live views"});
        let (code, v) = json_of(create(State(st.clone()), worker("gtm"), Json(body)).await).await;
        assert_eq!(code, StatusCode::ACCEPTED, "{v}");
        assert!(saw_outbound(&mut rx), "filing a held request publishes the outbound key");
        let id = v["id"].as_str().unwrap().to_string();
        let (code, v) = json_of(decide(&st, &HeaderMap::new(), &id, true, None).await).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        assert!(saw_outbound(&mut rx), "approving it publishes the outbound key again");
    }
}

