//! The signer's side: a page, and the calls it makes. No amux sign-in.
//!
//! What lets someone in, in order:
//! 1. The link. A checksum ties it to one document, one signer, one address and
//!    one version, so it cannot be guessed, moved to someone else, or used after
//!    the sender replaced it. It is after the `#`, which browsers do not send to
//!    servers or write in a Referer.
//! 2. A code sent to that address, or a passcode. A link alone shows the title, who
//!    sent it and part of the address: never the document.
//! 3. An hour's session, tied to that link, and spent by signing.
//!
//! The server writes the time, address and browser of every step itself, and every
//! refusal says what to do next.

use super::store::{self, Doc, Inputs, Kind, Signer, State as St, Status, Verify, Who};
use super::{agent, client_ip, finish, mail, pdf, pdf_response, Ctx, No, Parts, Peer, Res};
use crate::api::AppState;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;

/// What a signer agrees to. The history records its checksum with each signature.
pub const CONSENT: &str = "I agree to sign this document electronically and to receive it and any notices about it by email. My electronic signature is as binding as one on paper. I can decline here and ask the sender for paper instead, and I can keep a copy of everything I sign.";
pub fn consent_sha() -> String {
    hex::encode(Sha256::digest(CONSENT))
}

const CODE_SECS: i64 = 600;
const SESSION_SECS: i64 = 3600;
/// Wrong codes in a day before a link stops working.
const WRONG_MAX: i64 = 15;
const LINK_HEADER: &str = "x-sign-link";
const SESSION_HEADER: &str = "x-sign-session";

pub fn routes() -> Router<AppState> {
    let small = DefaultBodyLimit::max(16 * 1024);
    Router::new()
        .route("/pub/sign", get(|| async { axum::response::Redirect::permanent("/pub/sign/") }))
        .route("/pub/sign/", get(page))
        .route("/pub/sign/a/{file}", get(asset))
        .route("/pub/sign/api/open", post(open).layer(small))
        .route("/pub/sign/api/code", post(code).layer(small))
        .route("/pub/sign/api/verify", post(verify).layer(small))
        .route("/pub/sign/api/document", get(document))
        .route("/pub/sign/api/submit", post(submit).layer(DefaultBodyLimit::max(4 * 1024 * 1024)))
        .route("/pub/sign/api/decline", post(decline).layer(small))
        .route("/pub/sign/api/check", post(check).layer(small))
}

// ---------------------------------------------------------------------------
// The page
// ---------------------------------------------------------------------------

/// Nothing from another site, nothing inline, and no other site may frame it.
const CSP: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; worker-src 'self'; style-src 'self'; style-src-attr 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

fn guarded(kind: &'static str, cache: &'static str, body: impl Into<axum::body::Body>) -> Response {
    ([
        (header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, cache), (header::CONTENT_SECURITY_POLICY, CSP), (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"), (header::X_FRAME_OPTIONS, "DENY"),
    ], body.into()).into_response()
}

async fn page() -> Response {
    let html = include_str!("page/index.html").replace("__V__", amux_dashboard::asset_version());
    let mut r = guarded("text/html; charset=utf-8", "no-store", html);
    r.headers_mut().insert("x-robots-tag", header::HeaderValue::from_static("noindex, nofollow"));
    r
}

/// The page's own files. PDF.js and the fonts are the dashboard's copies, served
/// here because only `/pub/` is open to the outside on many hosts.
async fn asset(axum::extract::Path(file): axum::extract::Path<String>) -> Response {
    const KEEP: &str = "public, max-age=86400";
    let vendored = |path: &str, kind: &'static str| match amux_dashboard::asset(path) {
        Some(b) => guarded(kind, KEEP, b.into_owned()),
        None => StatusCode::NOT_FOUND.into_response(),
    };
    match file.as_str() {
        "sign.js" => guarded("text/javascript; charset=utf-8", KEEP, include_str!("page/sign.js")),
        "sign.css" => guarded("text/css; charset=utf-8", KEEP, include_str!("page/sign.css")),
        "pdf.mjs" => vendored("vendor/pdfjs/pdf.min.mjs", "text/javascript; charset=utf-8"),
        "pdf.worker.mjs" => vendored("vendor/pdfjs/pdf.worker.min.mjs", "text/javascript; charset=utf-8"),
        "inter.woff2" => vendored("vendor/fonts/inter.woff2", "font/woff2"),
        "caveat.woff2" => vendored("vendor/fonts/caveat.woff2", "font/woff2"),
        "dancing-script.woff2" => vendored("vendor/fonts/dancing-script.woff2", "font/woff2"),
        "homemade-apple.woff2" => vendored("vendor/fonts/homemade-apple.woff2", "font/woff2"),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

// ---------------------------------------------------------------------------
// Who is asking
// ---------------------------------------------------------------------------

/// Calls per address in a window. Bounded, and one IPv6 network counts as one.
struct Limiter(Mutex<HashMap<String, (i64, u32)>>);
static CHECKS: std::sync::LazyLock<Limiter> = std::sync::LazyLock::new(|| Limiter(Mutex::new(HashMap::new())));

impl Limiter {
    fn take(&self, what: &str, ip: &str, max: u32, secs: i64) -> Res<()> {
        let net = match ip.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V6(v)) => v.segments()[..4].iter().map(|s| format!("{s:x}")).collect::<Vec<_>>().join(":"),
            _ => ip.to_string(),
        };
        let t = store::now();
        let mut m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if m.len() > 20_000 {
            m.retain(|_, (until, _)| *until > t);
            if m.len() > 20_000 {
                m.clear();
            }
        }
        let e = m.entry(format!("{what} {net}")).or_insert((t + secs, 0));
        if e.0 <= t {
            *e = (t + secs, 0);
        }
        e.1 += 1;
        if e.1 > max {
            return Err(No::new(StatusCode::TOO_MANY_REQUESTS, "slow_down", "Too many tries from this network. Wait 15 minutes and try again."));
        }
        Ok(())
    }
}

fn bad_link() -> No {
    No::new(StatusCode::FORBIDDEN, "bad_link", "This link doesn't work. It may have been cut short: open it from the email again, or ask the sender for a new one.")
}

struct Asker {
    ctx: Ctx,
    /// Document id, signer id, link version.
    doc: String,
    signer: String,
    token: String,
    ip: String,
    agent: String,
}

fn asker(st: &AppState, p: &Parts, headers: &HeaderMap, peer: &Peer) -> Res<Asker> {
    let token = headers.get(LINK_HEADER).and_then(|v| v.to_str().ok()).unwrap_or("").trim().to_string();
    let parts: Vec<&str> = token.split('.').collect();
    let [doc, signer, _, _] = parts[..] else { return Err(bad_link()) };
    if token.len() > 200 {
        return Err(bad_link());
    }
    Ok(Asker { ctx: p.ctx(&st.store)?, doc: doc.into(), signer: signer.into(), token: token.clone(), ip: client_ip(headers, peer), agent: agent(headers) })
}

impl Asker {
    /// The signer this link is for, once the link checks.
    fn check<'a>(&self, d: &'a Doc) -> Res<&'a Signer> {
        let s = d.signer(&self.signer).ok_or_else(bad_link)?;
        if d.status != Status::Draft && store::same(&self.ctx.keys.link(&d.id, s), &self.token) {
            return Ok(s);
        }
        // An older version of a real link: say so instead of "doesn't work".
        let old = self.token.split('.').nth(2).and_then(|v| v.parse::<u32>().ok()).filter(|v| *v > 0 && *v < s.link);
        if old.is_some() {
            return Err(No::new(StatusCode::FORBIDDEN, "replaced_link", "The sender replaced this link. Use the newest email about this document."));
        }
        Err(bad_link())
    }
    fn who(&self, s: &Signer) -> Who {
        Who { actor: format!("signer:{}", s.email), ip: self.ip.clone(), agent: self.agent.clone() }
    }
    /// Which rows of codes and sessions are this link's.
    fn key(s: &Signer) -> String {
        format!("{}.{}", s.id, s.link)
    }
    async fn doc(&self) -> Res<Doc> {
        let (k, id) = (self.ctx.keys.clone(), self.doc.clone());
        // A made-up id reads the same as a bad checksum.
        store::read(&self.ctx.store, move |c| store::load(c, &k, &id)).await.map_err(|e| if e.code == "not_found" { bad_link() } else { e })
    }
}

/// `z••@example.com`
fn masked(email: &str) -> String {
    match email.split_once('@') {
        Some((u, h)) => format!("{}\u{2022}\u{2022}\u{2022}@{h}", u.chars().next().unwrap_or('\u{2022}')),
        None => "\u{2022}\u{2022}\u{2022}".into(),
    }
}

/// Where this signer stands: `sign`, `waiting`, `signed`, `completed`, `declined`,
/// `voided` or `expired`.
fn standing(d: &Doc, s: &Signer) -> &'static str {
    match d.status {
        Status::Completed => "completed",
        Status::Finishing => "signed",
        Status::Declined => "declined",
        Status::Voided | Status::Draft => "voided",
        Status::Expired => "expired",
        Status::Sent if s.state == St::Signed => "signed",
        Status::Sent if d.expires_at.is_some_and(|t| t <= store::now()) => "expired",
        Status::Sent if !d.ready(&s.id) => "waiting",
        Status::Sent => "sign",
    }
}

fn may_open(d: &Doc, s: &Signer) -> Res<()> {
    let m = match standing(d, s) {
        "sign" | "signed" | "completed" => return Ok(()),
        "waiting" => "It isn't your turn yet. You'll get an email when it is.",
        "declined" => "A signer declined, so this document can't be signed.",
        "expired" => "This document expired. Ask the sender to send it again.",
        _ => "The sender cancelled this document.",
    };
    Err(No::new(StatusCode::CONFLICT, "not_open", m))
}

fn summary(ctx: &Ctx, d: &Doc, s: &Signer) -> Value {
    json!({
        "title": d.title, "org": ctx.org(), "sender": d.sender, "message": d.message, "state": standing(d, s), "verify": s.verify,
        "name": s.name, "email_hint": masked(&s.email), "expires_at": d.expires_at, "reason": if d.status == Status::Declined || d.status == Status::Voided { d.reason.as_str() } else { "" },
        "signed": d.signers.iter().filter(|s| s.state == St::Signed).count(), "of": d.signers.len(),
    })
}

/// The link was opened: what it is, and nothing from inside it.
async fn open(State(st): State<AppState>, Extension(p): Extension<Parts>, peer: Peer, headers: HeaderMap) -> Res<Response> {
    let a = asker(&st, &p, &headers, &peer)?;
    CHECKS.take("open", &a.ip, 120, 900)?;
    let d = a.doc().await?;
    let s = a.check(&d)?;
    let v = summary(&a.ctx, &d, s);
    if matches!(s.state, St::Sent | St::Opened) && standing(&d, s) == "sign" {
        let (id, who) = (s.id.clone(), a.who(s));
        store::change(&st.store, &a.ctx.keys, &d.id, move |c, d, log| {
            // Once per address in ten minutes: a reload is not a new event.
            let seen: i64 = c.query_row(
                "SELECT COUNT(*) FROM sig_events WHERE doc_id=?1 AND json_extract(body,'$.kind')='opened' AND json_extract(body,'$.signer')=?2 AND json_extract(body,'$.ip')=?3 AND json_extract(body,'$.at')>?4",
                params![d.id, id, who.ip, store::now() - 600], |r| r.get(0))?;
            let s = d.signer_mut(&id)?;
            if matches!(s.state, St::Sent) { s.state = St::Opened; }
            s.opened_at = s.opened_at.or(Some(store::now()));
            if seen == 0 { log.add(&who, "opened", &id, Value::Null); }
            Ok(())
        }).await?;
    }
    Ok(Json(v).into_response())
}

fn wrong_today(c: &rusqlite::Connection, doc: &str, link: &str) -> Res<()> {
    let n: i64 = c.query_row("SELECT COUNT(*) FROM sig_codes WHERE doc_id=?1 AND link=?2 AND hash IS NULL AND at>?3", params![doc, link, store::now() - 86400], |r| r.get(0))?;
    if n >= WRONG_MAX {
        return Err(No::new(StatusCode::FORBIDDEN, "locked", "This link is locked for a day after too many wrong tries. Ask the sender for a new one."));
    }
    Ok(())
}

/// Email this signer a code.
async fn code(State(st): State<AppState>, Extension(p): Extension<Parts>, peer: Peer, headers: HeaderMap) -> Res<Response> {
    let a = asker(&st, &p, &headers, &peer)?;
    CHECKS.take("code", &a.ip, 20, 900)?;
    let mut n = [0u8; 8];
    getrandom::fill(&mut n).map_err(No::internal)?;
    let code = format!("{:06}", u64::from_be_bytes(n) % 1_000_000);
    let d = a.doc().await?;
    let s = a.check(&d)?.clone();
    if s.verify != Verify::Email {
        return Err(No::bad("passcode", "This document opens with a passcode. Ask the sender for it."));
    }
    may_open(&d, &s)?;
    let (link, hash, who, sid) = (Asker::key(&s), a.ctx.keys.tag("codes", &[&d.id, &Asker::key(&s), &code]), a.who(&s), s.id.clone());
    store::change(&st.store, &a.ctx.keys, &d.id, move |c, d, log| {
        wrong_today(c, &d.id, &link)?;
        let t = store::now();
        let since = |secs: i64| c.query_row("SELECT COUNT(*) FROM sig_codes WHERE doc_id=?1 AND link=?2 AND hash IS NOT NULL AND at>?3", params![d.id, link, t - secs], |r| r.get::<_, i64>(0));
        if since(25)? > 0 {
            return Err(No::new(StatusCode::TOO_MANY_REQUESTS, "just_sent", "A code was just sent. Give it a moment to arrive."));
        }
        if since(900)? >= 4 || since(86400)? >= 12 {
            return Err(No::new(StatusCode::TOO_MANY_REQUESTS, "too_many_codes", "Too many codes were sent. Use the newest one, or try again later."));
        }
        // A new code ends the one before it.
        c.execute("UPDATE sig_codes SET spent=1 WHERE doc_id=?1 AND link=?2 AND hash IS NOT NULL", params![d.id, link])?;
        c.execute("INSERT INTO sig_codes (doc_id,link,at,hash) VALUES (?1,?2,?3,?4)", params![d.id, link, t, hash])?;
        log.add(&who, "code_sent", &sid, Value::Null);
        Ok(())
    }).await?;
    let w = mail::code_words(&d, &s, &a.ctx.org(), &code);
    let from = a.ctx.from(&d).map_err(|e| No::new(StatusCode::SERVICE_UNAVAILABLE, "no_mail", e))?;
    let m = mail::Mail { from, from_name: d.sender.name.clone(), to: s.email.clone(), reply_to: d.sender.email.clone(), subject: w.subject, plain: w.plain, html: w.html, attachments: vec![] };
    if let Err(e) = a.ctx.mailer.send(&m).await {
        tracing::warn!(error = %e, verdict = "signature_code_not_sent", measured = true, n_considered = 1, "a signer's code was not emailed");
        return Err(No::new(StatusCode::BAD_GATEWAY, "mail_failed", "The code could not be emailed. Try again in a minute, or tell the sender."));
    }
    Ok(Json(json!({ "sent_to": masked(&s.email) })).into_response())
}

#[derive(Deserialize)]
struct Try {
    code: String,
}

/// Check a code or a passcode and open an hour's session.
async fn verify(State(st): State<AppState>, Extension(p): Extension<Parts>, peer: Peer, headers: HeaderMap, Json(t): Json<Try>) -> Res<Response> {
    let a = asker(&st, &p, &headers, &peer)?;
    CHECKS.take("verify", &a.ip, 30, 900)?;
    let d = a.doc().await?;
    let s = a.check(&d)?.clone();
    may_open(&d, &s)?;
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(No::internal)?;
    let session = hex::encode(raw);
    let given = t.code.trim().to_string();
    let (k, link, who, sid, sess) = (a.ctx.keys.clone(), Asker::key(&s), a.who(&s), s.id.clone(), hex::encode(Sha256::digest(&session)));
    let (d, left) = store::change(&st.store, &a.ctx.keys, &d.id, move |c, d, log| {
        wrong_today(c, &d.id, &link)?;
        let t = store::now();
        let s = d.signer(&sid).ok_or_else(bad_link)?;
        let good = if s.verify == Verify::Passcode {
            s.passcode.as_deref().is_some_and(|h| store::same(h, &k.tag("passcodes", &[&d.id, &sid, &given])))
        } else {
            let digits: String = given.chars().filter(|c| c.is_ascii_digit()).collect();
            let row = c.query_row("SELECT id, hash FROM sig_codes WHERE doc_id=?1 AND link=?2 AND hash IS NOT NULL AND spent=0 AND tries<5 AND at>?3 ORDER BY id DESC LIMIT 1",
                params![d.id, link, t - CODE_SECS], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)));
            match row {
                Ok((id, hash)) => {
                    let ok = store::same(&hash, &k.tag("codes", &[&d.id, &link, &digits]));
                    c.execute("UPDATE sig_codes SET tries=tries+1, spent=?2 WHERE id=?1", params![id, ok])?;
                    ok
                }
                Err(rusqlite::Error::QueryReturnedNoRows) => return Err(No::new(StatusCode::CONFLICT, "code_expired", "That code no longer works. Send a new one.")),
                Err(e) => return Err(e.into()),
            }
        };
        if !good {
            c.execute("INSERT INTO sig_codes (doc_id,link,at) VALUES (?1,?2,?3)", params![d.id, link, t])?;
            log.add(&who, "wrong_code", &sid, Value::Null);
            return Ok(false);
        }
        c.execute("DELETE FROM sig_sessions WHERE expires<?1", [t])?;
        c.execute("INSERT INTO sig_sessions (hash,doc_id,link,expires) VALUES (?1,?2,?3,?4)", params![sess, d.id, link, t + SESSION_SECS])?;
        d.signer_mut(&sid)?.verified_at = Some(t);
        log.add(&who, "verified", &sid, Value::Null);
        Ok(true)
    }).await?;
    if !left {
        return Err(No::new(StatusCode::UNAUTHORIZED, "wrong_code", if s.verify == Verify::Email { "That code isn't right. Check the newest email." } else { "That passcode isn't right." }));
    }
    let s = a.check(&d)?;
    let mut v = summary(&a.ctx, &d, s);
    v["session"] = json!(session);
    v["session_seconds"] = json!(SESSION_SECS);
    v["pages"] = json!(d.pages);
    v["sha256"] = json!(d.source);
    v["consent"] = json!(CONSENT);
    v["email"] = json!(s.email);
    v["fields"] = json!(d.fields.iter().filter(|f| f.signer == s.id).collect::<Vec<_>>());
    Ok(Json(v).into_response())
}

/// The session behind a request, for this very link.
async fn session(a: &Asker, headers: &HeaderMap) -> Res<(Doc, Signer, String)> {
    let d = a.doc().await?;
    let s = a.check(&d)?.clone();
    let raw = headers.get(SESSION_HEADER).and_then(|v| v.to_str().ok()).unwrap_or("");
    let hash = hex::encode(Sha256::digest(raw));
    let (h, id, link) = (hash.clone(), d.id.clone(), Asker::key(&s));
    let ok = store::read(&a.ctx.store, move |c| {
        Ok(c.query_row("SELECT COUNT(*) FROM sig_sessions WHERE hash=?1 AND doc_id=?2 AND link=?3 AND expires>?4", params![h, id, link, store::now()], |r| r.get::<_, i64>(0))?)
    }).await? == 1;
    if !ok {
        return Err(No::new(StatusCode::UNAUTHORIZED, "session_ended", "Your hour is up. Enter a new code to go on: what you filled in is still here."));
    }
    Ok((d, s, hash))
}

/// The PDF to read: with earlier signatures on it, or the finished one.
async fn document(State(st): State<AppState>, Extension(p): Extension<Parts>, peer: Peer, headers: HeaderMap) -> Res<Response> {
    let a = asker(&st, &p, &headers, &peer)?;
    let (d, s, _) = session(&a, &headers).await?;
    may_open(&d, &s)?;
    // Drawing a large file takes memory: two at a time.
    static DRAW: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let (ctx, d2) = (a.ctx.clone(), d.clone());
    if let Some(sha) = &d.finished {
        return Ok(pdf_response(store::get_file(&ctx.home, sha)?, &mail::file_name(&d, "signed")));
    }
    let _turn = DRAW.acquire().await.map_err(No::internal)?;
    let k = ctx.keys.clone();
    let id = d.id.clone();
    let values = store::read(&ctx.store, move |c| store::inputs(c, &k, &id)).await?;
    let b = tokio::task::spawn_blocking(move || {
        let src = store::get_file(&ctx.home, &d2.source)?;
        if values.is_empty() { Ok(src) } else { pdf::render(&src, &finish::marks(&d2, &values), None, None, None).map_err(No::internal) }
    }).await.map_err(No::internal)??;
    Ok(pdf_response(b, &d.source_name))
}

#[derive(Deserialize)]
struct Signed {
    name: String,
    consent: bool,
    /// The document they read.
    sha256: String,
    /// Minutes their clock is ahead of UTC, for the date they sign.
    #[serde(default)]
    tz_minutes: i32,
    values: HashMap<String, Value>,
}

fn incomplete(m: impl Into<String>) -> No {
    No::bad("incomplete", m)
}

/// What a field may hold. Anything stored here can be drawn later.
fn accepted(kind: Kind, label: &str, v: &Value) -> Res<Option<Value>> {
    let text_ok = |t: &str| t.chars().count() <= store::MAX_TEXT && !t.chars().any(char::is_control);
    let pic = |p: &str| -> Res<pdf::Image> {
        if p.len() > 700_000 {
            return Err(incomplete("The signature picture is too large. Draw or type it again."));
        }
        let img = finish::picture(p).map_err(incomplete)?;
        if img.has_ink() { Ok(img) } else { Err(incomplete(format!("{label} is empty."))) }
    };
    Ok(match (kind, v) {
        (_, Value::Null) => None,
        (Kind::Checkbox, Value::Bool(b)) => b.then_some(json!(true)),
        (Kind::Checkbox, _) => return Err(incomplete(format!("{label} is ticked or not."))),
        (k, Value::String(p)) if k.is_picture() => {
            pic(p)?;
            Some(json!(p))
        }
        (k, _) if k.is_picture() => return Err(incomplete(format!("{label} needs a signature."))),
        (_, Value::String(t)) if t.trim().is_empty() => None,
        (_, Value::String(t)) if text_ok(t) && pdf::can_draw(t) => Some(json!(t.trim())),
        // Words the document's font has no shapes for come with a picture of them.
        (_, Value::Object(o)) => {
            let (t, p) = (o.get("text").and_then(Value::as_str).unwrap_or(""), o.get("png").and_then(Value::as_str).unwrap_or(""));
            if t.trim().is_empty() || !text_ok(t) {
                return Err(incomplete(format!("{label} can't be used.")));
            }
            if pdf::can_draw(t) { Some(json!(t.trim())) } else {
                pic(p)?;
                Some(json!({ "text": t.trim(), "png": p }))
            }
        }
        _ => return Err(incomplete(format!("{label} is too long, or has characters that can't be printed."))),
    })
}

fn labelled(k: Kind, label: &str) -> String {
    if !label.is_empty() {
        return format!("\u{201c}{label}\u{201d}");
    }
    match k {
        Kind::Signature => "Your signature", Kind::Initials => "Your initials", Kind::Name => "Your name", Kind::Date => "The date",
        Kind::Title => "Your job title", Kind::Company => "Your company", Kind::Text => "A text box", Kind::Checkbox => "A checkbox",
    }.into()
}

fn collect(d: &Doc, s: &Signer, g: &Signed) -> Res<Inputs> {
    let mine: Vec<_> = d.fields.iter().filter(|f| f.signer == s.id).collect();
    if let Some(x) = g.values.keys().find(|k| !mine.iter().any(|f| &f.id == *k)) {
        return Err(No::new(StatusCode::FORBIDDEN, "not_yours", format!("Field {x} is not yours to fill in.")));
    }
    let mut out = Inputs::new();
    for f in mine {
        let label = labelled(f.kind, &f.label);
        let v = if f.kind == Kind::Date {
            // The server's clock, on the day it is where they are.
            let day = chrono::Utc::now() + chrono::Duration::minutes(g.tz_minutes.clamp(-840, 840) as i64);
            Some(json!(day.format("%b %-d, %Y").to_string()))
        } else {
            accepted(f.kind, &label, g.values.get(&f.id).unwrap_or(&Value::Null))?
        };
        match v {
            Some(v) => { out.insert(f.id.clone(), v); }
            None if f.required => return Err(incomplete(format!("{label} is still needed, on page {}.", f.at.page))),
            None => {}
        }
    }
    Ok(out)
}

/// The one place a signature is written.
async fn submit(State(st): State<AppState>, Extension(p): Extension<Parts>, peer: Peer, headers: HeaderMap, body: Bytes) -> Res<Response> {
    let a = asker(&st, &p, &headers, &peer)?;
    // Who they are first: nobody else's body is read.
    let (d, s, sess) = session(&a, &headers).await?;
    let g: Signed = serde_json::from_slice(&body).map_err(|_| No::bad("bad_request", "This page is out of date. Reload it and try again."))?;
    let name = super::line(&g.name, 120);
    if name.is_empty() {
        return Err(incomplete("Type your full name."));
    }
    if !g.consent {
        return Err(incomplete("Tick the box to agree to sign electronically."));
    }
    if g.sha256 != d.source {
        return Err(No::new(StatusCode::CONFLICT, "other_document", "The document changed since you opened it. Reload this page."));
    }
    let (id, sid) = (d.id.clone(), s.id.clone());
    let (d2, s2) = (d.clone(), s.clone());
    let values = tokio::task::spawn_blocking(move || collect(&d2, &s2, &g)).await.map_err(No::internal)??;
    let (k, who, link) = (a.ctx.keys.clone(), a.who(&s), s.link);
    let mailed = !a.ctx.mailer.accounts().is_empty();
    let (d, ()) = store::change(&st.store, &a.ctx.keys, &id, move |c, d, log| {
        // Everything is asked again inside the write: two tabs, a cancel or a
        // replaced link may have come first.
        let s = d.signer(&sid).filter(|s| s.link == link).ok_or_else(bad_link)?;
        if s.state == St::Signed {
            return Err(No::new(StatusCode::CONFLICT, "already_signed", "You have already signed this document."));
        }
        if standing(d, s) != "sign" {
            return Err(may_open(d, s).err().unwrap_or_else(bad_link));
        }
        if c.execute("DELETE FROM sig_sessions WHERE hash=?1", [&sess])? != 1 {
            return Err(No::new(StatusCode::UNAUTHORIZED, "session_ended", "Your hour is up. Enter a new code to go on."));
        }
        store::put_inputs(c, &k, &d.id, &sid, &values)?;
        let filled = hex::encode(Sha256::digest(json!(values).to_string()));
        let sha = d.source.clone();
        let s = d.signer_mut(&sid)?;
        s.state = St::Signed;
        s.signed_at = Some(store::now());
        s.signed_name = Some(name.clone());
        (s.ip, s.agent) = (Some(who.ip.clone()), Some(who.agent.clone()));
        log.add(&who, "signed", &sid, json!({ "name": name, "document_sha256": sha, "values_sha256": filled, "consent_sha256": consent_sha() }));
        if d.all_signed() {
            d.status = Status::Finishing;
            Ok(())
        } else {
            super::invite_ready(c, d, mailed)
        }
    }).await?;
    tracing::info!(id = %d.id, left = d.signers.iter().filter(|s| s.state != St::Signed).count(), verdict = "signature_signed", measured = true, n_considered = d.signers.len(), "a signer signed");
    a.ctx.nudge();
    Ok(Json(json!({ "ok": true, "everyone": d.all_signed(), "mailed": mailed })).into_response())
}

#[derive(Deserialize)]
struct NoThanks {
    reason: String,
}

async fn decline(State(st): State<AppState>, Extension(p): Extension<Parts>, peer: Peer, headers: HeaderMap, Json(n): Json<NoThanks>) -> Res<Response> {
    let a = asker(&st, &p, &headers, &peer)?;
    let (d, s, _) = session(&a, &headers).await?;
    let reason = super::line(&n.reason, 1000);
    if reason.is_empty() {
        return Err(incomplete("Say why, so the sender knows what to do next."));
    }
    let (sid, who) = (s.id.clone(), a.who(&s));
    let mailed = !a.ctx.mailer.accounts().is_empty();
    store::change(&st.store, &a.ctx.keys, &d.id, move |c, d, log| {
        let s = d.signer(&sid).ok_or_else(bad_link)?;
        if standing(d, s) != "sign" {
            return Err(may_open(d, s).err().unwrap_or_else(|| No::new(StatusCode::CONFLICT, "already_signed", "You have already signed this document.")));
        }
        d.signer_mut(&sid)?.state = St::Declined;
        d.status = Status::Declined;
        d.finished_at = Some(store::now());
        d.reason = reason;
        log.add(&who, "declined", &sid, json!({ "reason": d.reason }));
        c.execute("DELETE FROM sig_sessions WHERE doc_id=?1", [&d.id])?;
        if mailed { mail::queue_all(c, d, "declined", |s| s.state != St::Waiting && s.id != sid) } else { Ok(()) }
    }).await?;
    a.ctx.nudge();
    Ok(Json(json!({ "ok": true })).into_response())
}

#[derive(Deserialize)]
struct Print {
    sha256: String,
}

/// Whether a file with this checksum was completed here. The browser works out the
/// checksum, so the file itself is never uploaded.
async fn check(State(st): State<AppState>, Extension(p): Extension<Parts>, peer: Peer, headers: HeaderMap, Json(f): Json<Print>) -> Res<Response> {
    CHECKS.take("check", &client_ip(&headers, &peer), 60, 900)?;
    let ctx = p.ctx(&st.store)?;
    let k = ctx.keys.clone();
    let hit = store::read(&st.store, move |c| {
        let id = match c.query_row("SELECT id FROM sig_docs WHERE status='completed' AND json_extract(body,'$.finished')=?1", [&f.sha256.to_lowercase()], |r| r.get::<_, String>(0)) {
            Ok(id) => id,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        store::load(c, &k, &id).map(Some)
    }).await?;
    Ok(Json(match hit {
        Some(d) => json!({ "genuine": true, "id": d.id, "completed_at": d.finished_at, "signers": d.signers.len(), "org": ctx.org() }),
        None => json!({ "genuine": false }),
    }).into_response())
}
