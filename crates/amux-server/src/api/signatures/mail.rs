//! The email Signatures sends: what it says, and how it leaves.
//!
//! It leaves from a connected Gmail or Workspace account, or through any SMTP
//! server (`AMUX_SMTP_*`), so a host with neither Google nor a mail program can
//! still send. With no email at all, a sender copies each signer's link and gives
//! the signer a passcode.
//!
//! Every message is queued in the same write as the change it is about
//! ([`queue`]) and sent by [`flush`], so a failed send is retried and never lost,
//! and never undoes what it was telling someone about.

use super::store::{self, Doc, Log, Signer, Who};
use super::{Ctx, Res};
use crate::integrations::email::{build_rfc822, format_from, Attachment, GmailClient, MimeSpec};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

/// A finished PDF larger than this goes as a link.
const ATTACH_MAX: usize = 12 * 1024 * 1024;
/// Seconds until the next try, by how many have failed.
const BACKOFF: [i64; 5] = [60, 300, 1800, 7200, 21600];

#[derive(Debug, Clone, Default)]
pub struct Mail {
    /// The account it leaves from.
    pub from: String,
    pub from_name: String,
    pub to: String,
    pub reply_to: String,
    pub subject: String,
    pub plain: String,
    pub html: String,
    pub attachments: Vec<Attachment>,
}

#[async_trait::async_trait]
pub trait Mailer: Send + Sync {
    /// Addresses this server can send from.
    fn accounts(&self) -> Vec<String>;
    /// The one to use when nobody chose. Never a guess among several: a contract
    /// must not leave from whichever mailbox happens to come first.
    fn usual(&self) -> Option<String> {
        match &self.accounts()[..] {
            [only] => Some(only.clone()),
            _ => None,
        }
    }
    async fn send(&self, m: &Mail) -> Result<(), String>;
}

/// Gmail when the address is a connected account, else SMTP.
pub struct Live(pub Arc<GmailClient>);

struct Smtp {
    host: String,
    port: u16,
    user: String,
    password: String,
    from: String,
}

fn smtp(home: &Path) -> Option<Smtp> {
    let get = |k: &str| crate::api::settings::effective_env(home, k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let host = get("AMUX_SMTP_HOST")?;
    let user = get("AMUX_SMTP_USER").unwrap_or_default();
    let from = get("AMUX_SMTP_FROM").or_else(|| user.contains('@').then(|| user.clone()))?;
    Some(Smtp { host, port: get("AMUX_SMTP_PORT").and_then(|p| p.parse().ok()).unwrap_or(587), user, password: get("AMUX_SMTP_PASSWORD").unwrap_or_default(), from })
}

fn loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

impl Smtp {
    /// 465 is TLS from the start; any other port must upgrade to TLS before the
    /// password is sent. Only a mail server on this machine is spoken to in the clear.
    async fn send(&self, to: &str, raw: &[u8]) -> Result<(), String> {
        use lettre::transport::smtp::{authentication::Credentials, AsyncSmtpTransport};
        use lettre::{address::Envelope, AsyncTransport, Tokio1Executor};
        type T = AsyncSmtpTransport<Tokio1Executor>;
        let b = if self.port == 465 {
            T::relay(&self.host).map_err(|e| e.to_string())?
        } else if loopback(&self.host) {
            T::builder_dangerous(&self.host)
        } else {
            T::starttls_relay(&self.host).map_err(|e| e.to_string())?
        };
        let b = b.port(self.port).timeout(Some(std::time::Duration::from_secs(30)));
        let b = if self.user.is_empty() { b } else { b.credentials(Credentials::new(self.user.clone(), self.password.clone())) };
        let addr = |a: &str| a.parse().map_err(|_| format!("{a} is not an email address"));
        let env = Envelope::new(Some(addr(&self.from)?), vec![addr(to)?]).map_err(|e| e.to_string())?;
        b.build().send_raw(&env, raw).await.map(|_| ()).map_err(|e| format!("the mail server refused it: {e}"))
    }
}

#[async_trait::async_trait]
impl Mailer for Live {
    fn accounts(&self) -> Vec<String> {
        let mut a = self.0.connected_accounts();
        if let Some(s) = smtp(self.0.home()) {
            a.retain(|x| !x.eq_ignore_ascii_case(&s.from));
            a.insert(0, s.from);
        }
        a
    }

    fn usual(&self) -> Option<String> {
        // A mail server was set up for this on purpose.
        if let Some(s) = smtp(self.0.home()) {
            return Some(s.from);
        }
        match &self.0.connected_accounts()[..] {
            [only] => Some(only.clone()),
            _ => None,
        }
    }

    async fn send(&self, m: &Mail) -> Result<(), String> {
        let home = self.0.home().to_path_buf();
        let relay = smtp(&home).filter(|s| s.from.eq_ignore_ascii_case(&m.from));
        let mut extra = vec![("Auto-Submitted".to_string(), "auto-generated".to_string())];
        if !m.reply_to.is_empty() && !m.reply_to.eq_ignore_ascii_case(&m.from) {
            extra.push(("Reply-To".into(), m.reply_to.clone()));
        }
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).map_err(|e| e.to_string())?;
        let id = hex::encode(id);
        if relay.is_some() {
            let host = m.from.rsplit('@').next().unwrap_or("localhost");
            extra.push(("Date".into(), chrono::Utc::now().to_rfc2822()));
            extra.push(("Message-ID".into(), format!("<{id}@{host}>")));
        }
        let raw = build_rfc822(&MimeSpec {
            from: &format_from(&m.from_name, &m.from), to: &m.to, cc: "", subject: &m.subject, in_reply_to: "", references: "",
            plain: &m.plain, html: &m.html, boundary: &format!("=_amux_{id}"), attachments: &m.attachments, extra_headers: &extra,
        });
        let via = if relay.is_some() { "smtp" } else { "gmail" };
        match relay {
            Some(s) => s.send(&m.to, raw.as_bytes()).await?,
            None => self.0.send_raw(&m.from, raw.as_bytes()).await?,
        }
        crate::integrations::email::email_log(&home, json!({
            "session": "signatures", "endpoint": "signatures", "from": m.from, "to": m.to, "subject": m.subject, "via": via,
        }));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Words
// ---------------------------------------------------------------------------

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// One plain, readable layout: a heading, short paragraphs, one button, a footer.
/// Tables and inline styles because that is what mail programs keep.
fn html(org: &str, heading: &str, paras: &[String], quote: &str, button: Option<(&str, &str)>, foot: &str) -> String {
    let p = |t: &str| format!("<p style=\"margin:0 0 14px;font-size:15px;line-height:1.55;color:#1f2733\">{}</p>", esc(t));
    let mut inner = format!("<h1 style=\"margin:0 0 16px;font-size:20px;line-height:1.35;font-weight:600;color:#10151d\">{}</h1>", esc(heading));
    inner.extend(paras.iter().map(|t| p(t)));
    if !quote.is_empty() {
        inner.push_str(&format!("<div style=\"margin:0 0 16px;padding:12px 14px;background:#f4f6f9;border-radius:8px;font-size:15px;line-height:1.55;color:#1f2733\">{}</div>", esc(quote).replace('\n', "<br>")));
    }
    if let Some((label, url)) = button {
        inner.push_str(&format!(
            "<table role=\"presentation\" cellpadding=\"0\" cellspacing=\"0\" style=\"margin:6px 0 18px\"><tr><td style=\"background:#1d4ed8;border-radius:8px\"><a href=\"{}\" style=\"display:inline-block;padding:13px 24px;font-size:15px;font-weight:600;color:#ffffff;text-decoration:none\">{}</a></td></tr></table>",
            esc(url), esc(label)));
    }
    let brand = if org.is_empty() { String::new() } else { format!("<div style=\"padding:0 4px 12px;font-size:14px;font-weight:600;color:#4b5563\">{}</div>", esc(org)) };
    format!(
        "<!doctype html><html><body style=\"margin:0;padding:24px 12px;background:#eef1f5;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Helvetica,Arial,sans-serif\">\
         <table role=\"presentation\" width=\"100%\" cellpadding=\"0\" cellspacing=\"0\"><tr><td align=\"center\"><table role=\"presentation\" cellpadding=\"0\" cellspacing=\"0\" style=\"width:100%;max-width:560px;text-align:left\"><tr><td>{brand}\
         <div style=\"background:#ffffff;border:1px solid #dfe3ea;border-radius:12px;padding:28px 26px 14px\">{inner}</div>\
         <div style=\"padding:14px 4px;font-size:12px;line-height:1.5;color:#6b7280\">{}</div></td></tr></table></td></tr></table></body></html>",
        esc(foot))
}

fn day(t: i64) -> String {
    chrono::DateTime::from_timestamp(t, 0).map(|d| d.format("%B %-d, %Y").to_string()).unwrap_or_default()
}

fn sender_line(d: &Doc) -> String {
    if d.sender.name.is_empty() { d.sender.email.clone() } else { format!("{} ({})", d.sender.name, d.sender.email) }
}

pub struct Words {
    pub subject: String,
    pub plain: String,
    pub html: String,
}

/// What a message of `kind` says. `s` is the signer it is for, when it is for one.
pub fn words(d: &Doc, kind: &str, s: Option<&Signer>, org: &str, link: &str) -> Words {
    let who = if d.sender.name.is_empty() { d.sender.email.as_str() } else { d.sender.name.as_str() };
    let hello = s.map(|s| format!("Hello {},", s.name)).unwrap_or_else(|| "Hello,".into());
    let how = match s.map(|s| s.verify) {
        Some(store::Verify::Passcode) => format!("You will need the passcode {who} gave you."),
        _ => "To open it, you will get a 6-digit code at this address.".into(),
    };
    let due = d.expires_at.map(|t| format!("Please sign by {}.", day(t)));
    let others = d.signers.iter().filter(|s| s.state == store::State::Signed).filter_map(|s| s.signed_name.clone()).collect::<Vec<_>>().join(", ");
    let (subject, heading, mut paras, quote, button): (String, String, Vec<String>, String, Option<&str>) = match kind {
        "invite" => (format!("Please sign: {}", d.title), format!("{who} sent you a document to sign"),
            vec![hello, format!("Please review and sign \u{201c}{}\u{201d}. {how}", d.title)], d.message.clone(), Some("Review and sign")),
        "reminder" => (format!("Reminder to sign: {}", d.title), "This document is waiting for your signature".into(),
            vec![hello, format!("{who} is waiting for you to sign \u{201c}{}\u{201d}. {how}", d.title)], String::new(), Some("Review and sign")),
        "completed" => (format!("Signed by everyone: {}", d.title), "Everyone has signed".into(),
            vec![hello, format!("\u{201c}{}\u{201d} is complete. Signed by {others}.", d.title), "The signed PDF is attached, with a certificate that lists who signed, when and how each person was verified. Keep it for your records.".into()], String::new(), None),
        "declined" => {
            let by = d.signers.iter().find(|s| s.state == store::State::Declined).map(|s| s.name.clone()).unwrap_or_else(|| "A signer".into());
            (format!("Declined: {}", d.title), format!("{by} declined to sign"), vec![hello, format!("\u{201c}{}\u{201d} will not be completed. Nobody else can sign it.", d.title), "The reason they gave:".into()], d.reason.clone(), None)
        }
        "voided" => (format!("Cancelled: {}", d.title), format!("{who} cancelled this document"),
            vec![hello, format!("\u{201c}{}\u{201d} can no longer be signed. You don't need to do anything.", d.title)], d.reason.clone(), None),
        _ => (format!("Expired: {}", d.title), "This document expired before everyone signed".into(),
            vec![hello, format!("\u{201c}{}\u{201d} can no longer be signed. To finish it, open it in Signatures and send it again.", d.title)], String::new(), None),
    };
    if matches!(kind, "invite" | "reminder") {
        paras.extend(due);
    }
    let foot = match kind {
        "invite" | "reminder" => format!("Sent for {}. This link is yours alone: please don't forward it. If you weren't expecting this, reply to ask before you open it.", sender_line(d)),
        _ => format!("Sent for {}. Document {}.", sender_line(d), d.id),
    };
    let mut plain = vec![heading.clone()];
    plain.extend(paras.iter().cloned());
    if !quote.is_empty() {
        plain.push(quote.clone());
    }
    if let Some(b) = button {
        plain.push(format!("{b}: {link}"));
    }
    plain.push(foot.clone());
    Words { subject, plain: plain.join("\n\n"), html: html(org, &heading, &paras, &quote, button.map(|b| (b, link)), &foot) }
}

/// The email that carries a code.
pub fn code_words(d: &Doc, s: &Signer, org: &str, code: &str) -> Words {
    let heading = format!("Your code is {code}");
    let paras = vec![format!("Hello {},", s.name), format!("Enter this code to open \u{201c}{}\u{201d}. It works for 10 minutes.", d.title)];
    let foot = "Nobody will ever ask you for this code. If you didn't ask for it, you can ignore this email.".to_string();
    Words {
        subject: format!("{code} is your code to sign {}", d.title),
        plain: [vec![heading.clone()], paras.clone(), vec![foot.clone()]].concat().join("\n\n"),
        html: html(org, &heading, &paras, "", None, &foot),
    }
}

// ---------------------------------------------------------------------------
// The queue
// ---------------------------------------------------------------------------

/// Queue a message, in the write that causes it.
pub fn queue(c: &Connection, d: &Doc, kind: &str, signer: &str, to: &str) -> Res<()> {
    let t = store::now();
    c.execute("INSERT INTO sig_mail (doc_id,kind,signer,rcpt,next_at,at) VALUES (?1,?2,?3,?4,?5,?5)", params![d.id, kind, signer, to, t])?;
    Ok(())
}

/// Tell everyone who was told about the document, the sender included.
pub fn queue_all(c: &Connection, d: &Doc, kind: &str, signers: impl Fn(&Signer) -> bool) -> Res<()> {
    let mut told = std::collections::HashSet::new();
    for s in d.signers.iter().filter(|s| signers(s)) {
        if told.insert(s.email.to_lowercase()) {
            queue(c, d, kind, &s.id, &s.email)?;
        }
    }
    let cc = if kind == "completed" { &d.cc[..] } else { &[] };
    for e in cc.iter().map(|p| &p.email).chain([&d.sender.email]) {
        if !e.is_empty() && told.insert(e.to_lowercase()) {
            queue(c, d, kind, "", e)?;
        }
    }
    Ok(())
}

/// Send what is due. Returns how many were sent. Safe to call at any time: a row is
/// claimed before it is sent.
pub async fn flush(ctx: &Ctx) -> usize {
    let mut n = 0;
    for _ in 0..200 {
        let t = store::now();
        // Claimed by pushing its time out: a crash mid-send costs one retry.
        let row = store::write(&ctx.store, move |c| {
            let r = c.query_row("SELECT id, doc_id, kind, signer, rcpt, tries FROM sig_mail WHERE state='due' AND next_at<=?1 ORDER BY id LIMIT 1", [t],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, i64>(5)?)));
            match r {
                Ok(r) => {
                    c.execute("UPDATE sig_mail SET next_at=?2, tries=tries+1 WHERE id=?1", params![r.0, t + 300])?;
                    Ok(Some(r))
                }
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(e.into()),
            }
        }).await;
        let (id, doc, kind, signer, to, tries) = match row {
            Ok(Some(r)) => r,
            Ok(None) => break,
            Err(e) => {
                tracing::warn!(error = %e.message, verdict = "signature_mail_not_read", measured = false, n_considered = 0, "the signature mail queue could not be read");
                break;
            }
        };
        let sent = one(ctx, &doc, &kind, &signer, &to).await;
        let last = tries as usize >= BACKOFF.len();
        let (state, next, error) = match &sent {
            Ok(true) => ("sent", 0, String::new()),
            Ok(false) => ("dropped", 0, "no longer needed".into()),
            Err(e) if last => ("failed", 0, e.clone()),
            Err(e) => ("due", store::now() + BACKOFF[tries as usize], e.clone()),
        };
        n += usize::from(matches!(sent, Ok(true)));
        if let Err(e) = &sent {
            tracing::warn!(error = %e, kind, last, verdict = "signature_mail_failed", measured = true, n_considered = 1, "a signature email was not sent");
        }
        let k = ctx.keys.clone();
        let done = store::write(&ctx.store, move |c| {
            c.execute("UPDATE sig_mail SET state=?2, next_at=CASE WHEN ?3>0 THEN ?3 ELSE next_at END, error=?4 WHERE id=?1", params![id, state, next, error])?;
            if state == "sent" || state == "failed" {
                let mut d = store::load(c, &k, &doc)?;
                let mut log = Log::default();
                let detail = if state == "sent" { json!({ "email": kind, "to": to }) } else { json!({ "email": kind, "to": to, "error": error }) };
                log.add(&Who::amux(), if state == "sent" { "emailed" } else { "email_failed" }, &signer, detail);
                store::put(c, &k, &mut d, log)?;
            }
            Ok(())
        }).await;
        if let Err(e) = done {
            tracing::warn!(error = %e.message, verdict = "signature_mail_not_recorded", measured = true, n_considered = 1, "a signature email's result was not recorded");
        }
    }
    n
}

/// Send one message. `Ok(false)`: it no longer needs sending.
async fn one(ctx: &Ctx, doc: &str, kind: &str, signer: &str, to: &str) -> Result<bool, String> {
    let (k, id) = (ctx.keys.clone(), doc.to_string());
    let d = store::read(&ctx.store, move |c| store::load(c, &k, &id)).await.map_err(|e| e.message)?;
    let s = d.signer(signer);
    if matches!(kind, "invite" | "reminder") {
        let waiting = s.is_some_and(|s| matches!(s.state, store::State::Sent | store::State::Opened) && s.email.eq_ignore_ascii_case(to));
        if d.status != store::Status::Sent || !waiting {
            return Ok(false);
        }
    }
    let link = s.map(|s| ctx.link(&d, s)).unwrap_or_default();
    let w = words(&d, kind, s, &ctx.org(), &link);
    let mut m = Mail { from: ctx.from(&d)?, from_name: d.sender.name.clone(), to: to.into(), reply_to: d.sender.email.clone(), subject: w.subject, plain: w.plain, html: w.html, attachments: vec![] };
    if let ("completed", Some(sha)) = (kind, &d.finished) {
        let b = store::get_file(&ctx.home, sha).map_err(|e| e.message)?;
        let by_link = |m: &mut Mail| {
            let note = format!("The signed PDF is too large to attach. {}", if link.is_empty() { "Download it from Signatures.".to_string() } else { format!("Download it here: {link}") });
            m.attachments.clear();
            m.plain = m.plain.replace("The signed PDF is attached, with", &format!("{note} It has"));
            m.html = m.html.replace("The signed PDF is attached, with", &format!("{} It has", esc(&note)));
        };
        if b.len() > ATTACH_MAX {
            by_link(&mut m);
        } else {
            m.attachments.push(Attachment { filename: file_name(&d, "signed"), content_type: "application/pdf".into(), data: b });
            match ctx.mailer.send(&m).await {
                Err(e) if too_large(&e) => {
                    tracing::info!(verdict = "signature_mail_by_link", measured = true, n_considered = 1, document = %d.id, "the mail server takes no message this large, so the signed PDF goes as a link");
                    by_link(&mut m);
                }
                r => return r.map(|()| true),
            }
        }
    }
    ctx.mailer.send(&m).await.map(|()| true)
}

/// Whether a mail server said no to the size alone: 552, or 523 and 5.3.4 (RFC 5321, 4954 and 3463).
fn too_large(e: &str) -> bool {
    ["(552)", "(523)", "5.3.4"].iter().any(|c| e.contains(c))
}

/// `Master services agreement (signed).pdf`
pub fn file_name(d: &Doc, what: &str) -> String {
    let base: String = d.title.chars().map(|c| if c.is_control() || "/\\:*?\"<>|".contains(c) { ' ' } else { c }).take(90).collect();
    format!("{} ({what}).pdf", base.trim())
}

/// The messages of one document that did not go, for the sender to see.
pub fn problems(c: &Connection, doc: &str) -> Res<Vec<Value>> {
    let mut st = c.prepare("SELECT kind, rcpt, state, error, tries FROM sig_mail WHERE doc_id=?1 AND error<>'' AND state IN ('due','failed') ORDER BY id")?;
    let rows = st.query_map([doc], |r| {
        Ok(json!({ "email": r.get::<_, String>(0)?, "to": r.get::<_, String>(1)?, "gave_up": r.get::<_, String>(2)? == "failed", "error": r.get::<_, String>(3)?, "tries": r.get::<_, i64>(4)? }))
    })?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}
