//! What happens with nobody watching: the finished PDF, reminders, expiry, email.
//!
//! [`tick`] does all of it and can run at any time. It runs right after anything
//! changes and every minute from the `signatures` job, so a restart in the middle of
//! finishing a document costs a minute and nothing else.

use super::store::{self, Doc, Inputs, Kind, SealInfo, State, Status, Who};
use super::{mail, pdf, seal, Ctx, No, Parts, Res};
use base64::Engine;
use serde_json::json;
use std::collections::HashSet;
use std::sync::Mutex;

pub const JOB: &str = crate::runtime_jobs::registry::ids::SIGNATURES;

pub(crate) fn spawn(store: crate::db::SharedStore) -> crate::runtime_jobs::PeriodicTask {
    let parts = Parts::live();
    crate::runtime_jobs::spawn_periodic(JOB, 60, move || {
        let (parts, store) = (parts.clone(), store.clone());
        async move {
            // Nobody has used Signatures here: make no key and read no table.
            if !seal::dir(&parts.home).join("mac.key").exists() {
                return;
            }
            match parts.ctx(&store) {
                Ok(ctx) => tick(&ctx).await,
                Err(e) => tracing::error!(error = %e.message, verdict = "signature_job_failed", measured = false, n_considered = 0, "the signatures job could not start"),
            }
        }
    })
}

/// One at a time in this process: two runs would make the same PDF twice.
static BUSY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn tick(ctx: &Ctx) {
    let _one = BUSY.lock().await;
    let k = ctx.keys.clone();
    let open = store::read(&ctx.store, move |c| {
        let mut st = c.prepare("SELECT id FROM sig_docs WHERE status IN ('sent','finishing') ORDER BY updated_at")?;
        let ids = st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ids.into_iter().filter_map(|id| store::load(c, &k, &id).ok()).collect::<Vec<Doc>>())
    }).await;
    let open = match open {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!(error = %e.message, verdict = "signature_job_failed", measured = false, n_considered = 0, "open documents could not be read");
            vec![]
        }
    };
    let t = store::now();
    for d in &open {
        let r = if d.status == Status::Finishing {
            finish(ctx, d).await
        } else if d.expires_at.is_some_and(|e| e <= t) {
            expire(ctx, d).await
        } else {
            chase(ctx, d, t).await
        };
        if let Err(e) = r {
            once(&d.id, &e);
        }
    }
    mail::flush(ctx).await;
}

/// The same failure of the same document every minute is one line in the log.
fn once(id: &str, e: &No) {
    static SAID: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let mut said = SAID.lock().unwrap_or_else(|p| p.into_inner());
    let said = said.get_or_insert_with(HashSet::new);
    if said.len() > 1000 {
        said.clear();
    }
    if said.insert(format!("{id} {}", e.message)) {
        tracing::error!(id, error = %e.message, verdict = "signature_not_finished", measured = true, n_considered = 1, "a document could not be moved on; it is tried again every minute");
    }
}

async fn expire(ctx: &Ctx, d: &Doc) -> Res<()> {
    let mailed = !ctx.mailer.accounts().is_empty();
    store::change(&ctx.store, &ctx.keys, &d.id, move |c, d, log| {
        if d.status != Status::Sent {
            return Ok(());
        }
        d.status = Status::Expired;
        d.finished_at = Some(store::now());
        log.add(&Who::amux(), "expired", "", json!({ "after_days": d.expire_days }));
        if mailed { mail::queue_all(c, d, "expired", |_| false) } else { Ok(()) }
    }).await.map(|_| ())
}

/// Remind whoever has had it longer than the sender chose.
async fn chase(ctx: &Ctx, d: &Doc, t: i64) -> Res<()> {
    let due = move |d: &Doc| -> Vec<(String, String)> {
        let every = d.remind_days as i64 * 86400;
        if every == 0 {
            return vec![];
        }
        d.signers.iter().filter(|s| matches!(s.state, State::Sent | State::Opened) && s.reminded_at.or(s.invited_at).is_some_and(|at| t - at >= every)).map(|s| (s.id.clone(), s.email.clone())).collect()
    };
    if due(d).is_empty() || ctx.mailer.accounts().is_empty() {
        return Ok(());
    }
    store::change(&ctx.store, &ctx.keys, &d.id, move |c, d, log| {
        for (id, to) in due(d) {
            d.signer_mut(&id)?.reminded_at = Some(t);
            mail::queue(c, d, "reminder", &id, &to)?;
            log.add(&Who::amux(), "reminded", &id, json!({ "to": to, "automatic": true }));
        }
        Ok(())
    }).await.map(|_| ())
}

// ---------------------------------------------------------------------------
// The finished PDF
// ---------------------------------------------------------------------------

/// A stored picture, `data:image/png;base64,...`.
pub fn picture(v: &str) -> Result<pdf::Image, String> {
    let b = v.strip_prefix("data:image/png;base64,").ok_or("The signature picture is not a PNG.")?;
    pdf::png(&base64::engine::general_purpose::STANDARD.decode(b).map_err(|_| "The signature picture could not be read.")?)
}

/// What has been filled in so far, ready to draw.
pub fn marks(d: &Doc, v: &Inputs) -> Vec<(pdf::Place, pdf::Mark)> {
    d.fields.iter().filter_map(|f| {
        let x = v.get(&f.id)?;
        let mark = match f.kind {
            Kind::Checkbox => x.as_bool()?.then_some(pdf::Mark::Check)?,
            // Checked when it was accepted; if one is unreadable after all, the
            // document says so in its place and can still be finished.
            k if k.is_picture() => picture(x.as_str()?).map(pdf::Mark::Picture).unwrap_or_else(|_| pdf::Mark::Text("[signature picture unreadable]".into())),
            _ => match (x.as_str(), x["png"].as_str()) {
                (Some(t), _) => pdf::Mark::Text(t.into()),
                (None, Some(p)) => picture(p).map(pdf::Mark::Picture).unwrap_or_else(|_| pdf::Mark::Text(x["text"].as_str().unwrap_or("").into())),
                _ => return None,
            },
        };
        Some((f.at, mark))
    }).collect()
}

pub fn clock(t: i64) -> String {
    chrono::DateTime::from_timestamp(t, 0).map(|d| d.format("%Y-%m-%d %H:%M:%S UTC").to_string()).unwrap_or_default()
}

/// "Safari on iPhone", from a browser's own description of itself.
pub fn browser(agent: &str) -> String {
    let find = |list: &[(&str, &'static str)]| list.iter().find(|(k, _)| agent.contains(k)).map(|(_, n)| *n);
    let app = find(&[("Edg", "Edge"), ("OPR/", "Opera"), ("SamsungBrowser", "Samsung Internet"), ("Firefox/", "Firefox"), ("FxiOS", "Firefox"), ("CriOS", "Chrome"), ("Chrome/", "Chrome"), ("Safari/", "Safari")]);
    let on = find(&[("iPhone", "iPhone"), ("iPad", "iPad"), ("Android", "Android"), ("Windows", "Windows"), ("Mac OS X", "Mac"), ("CrOS", "ChromeOS"), ("Linux", "Linux")]);
    match (app, on) {
        (Some(a), Some(o)) => format!("{a} on {o}"),
        (Some(a), None) | (None, Some(a)) => a.into(),
        _ => String::new(),
    }
}

fn shown(s: &str, otherwise: &str) -> String {
    if pdf::can_draw(s) { s.into() } else { otherwise.into() }
}

fn certificate(ctx: &Ctx, d: &Doc, v: &Inputs, events: &[store::Event], sealed: bool) -> pdf::Certificate {
    let name = |id: &str| d.signer(id).map(|s| shown(s.signed_name.as_deref().unwrap_or(&s.name), &s.email)).unwrap_or_else(|| "A signer".into());
    let signers = d.signers.iter().map(|s| {
        let mut facts = vec![];
        if let Some(t) = s.signed_at { facts.push(("Signed".to_string(), clock(t))); }
        facts.push(("Verified by".into(), match s.verify { store::Verify::Email => "A code sent to this email address".into(), store::Verify::Passcode => "A passcode the sender gave them".into() }));
        if let Some(ip) = s.ip.as_ref().filter(|i| !i.is_empty()) { facts.push(("From".into(), [ip.clone(), browser(s.agent.as_deref().unwrap_or(""))].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join("  \u{b7}  "))); }
        let sig = d.fields.iter().find(|f| f.signer == s.id && f.kind == Kind::Signature).and_then(|f| v.get(&f.id)).and_then(|x| x.as_str()).and_then(|x| picture(x).ok());
        pdf::Signer { name: name(&s.id), email: s.email.clone(), role: shown(if s.role.is_empty() { "Signer" } else { &s.role }, "Signer"), status: "Signed".into(), facts, signature: sig }
    }).collect();
    let sender = if d.sender.name.is_empty() { d.sender.email.clone() } else { format!("{} <{}>", shown(&d.sender.name, "Sender"), d.sender.email) };
    let trail = events.iter().filter_map(|e| {
        let who = if e.signer.is_empty() { String::new() } else { name(&e.signer) };
        let what = match e.kind.as_str() {
            "sent" => "Sent for signature".to_string(),
            "emailed" if e.detail["email"] == "invite" => format!("Emailed to {}", e.detail["to"].as_str().unwrap_or("")),
            "reminded" => format!("Reminder sent to {who}"),
            "opened" => format!("{who} opened the link"),
            "verified" => format!("{who} proved who they are"),
            "changed" => format!("The sender changed a signer to {} ({})", shown(e.detail["to"]["name"].as_str().unwrap_or(""), "a new name"), e.detail["to"]["email"].as_str().unwrap_or("")),
            "new_link" => format!("The sender gave {who} a new link"),
            "signed" => format!("{who} agreed to sign electronically and signed"),
            _ => return None,
        };
        let from = [e.ip.clone(), browser(&e.agent)].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" \u{b7} ");
        Some((clock(e.at), what, from))
    }).collect();
    let mut facts = vec![("Pages".to_string(), d.pages.len().to_string()), ("Original SHA-256".into(), d.source.clone())];
    if let Some(t) = d.sent_at { facts.push(("Sent".into(), clock(t))); }
    let mut notes = vec![
        "Every signer agreed to use an electronic signature before signing. Times and addresses were recorded by the server, not by the signer's device.".to_string(),
        if sealed {
            "This file carries a digital seal over every byte of it. Open it in a PDF reader and look at its signature panel: it shows whether anything changed after it was completed.".into()
        } else {
            "This file is not digitally sealed.".into()
        },
    ];
    if let Some(b) = ctx.base().filter(|_| sealed) {
        notes.push(format!("To check a copy: {b}/pub/sign/#check"));
    }
    let org = ctx.org();
    if !org.is_empty() && pdf::can_draw(&org) { facts.insert(0, ("Organization".into(), org)); }
    pdf::Certificate { title: shown(&d.title, &shown(&d.source_name, "Signed document")), id: d.id.clone(), sender, facts, signers, trail, notes }
}

/// Draw, certify, seal, store, tell everyone.
async fn finish(ctx: &Ctx, d: &Doc) -> Res<()> {
    let (k, id) = (ctx.keys.clone(), d.id.clone());
    let (d, values, events) = store::read(&ctx.store, move |c| {
        let d = store::load(c, &k, &id)?;
        let v = store::inputs(c, &k, &id)?;
        let (e, whole) = store::history(c, &k, &d)?;
        if !whole {
            return Err(No::new(axum::http::StatusCode::CONFLICT, "history_changed", "This document's history was changed outside amux, so it was not certified."));
        }
        Ok((d, v, e))
    }).await?;
    if d.status != Status::Finishing || !d.all_signed() {
        return Ok(());
    }
    let (ctx2, id) = (ctx.clone(), d.id.clone());
    let (laid, sealer) = tokio::task::spawn_blocking(move || -> Res<_> {
        let src = store::get_file(&ctx2.home, &d.source)?;
        let sealer = ctx2.sealer().map_err(No::internal)?;
        let cert = certificate(&ctx2, &d, &values, &events, true);
        let org = ctx2.org();
        let spot = pdf::SealSpot { name: if org.is_empty() { "amux" } else { &org }, reason: "Signed by everyone listed in its certificate", at: chrono::Utc::now() };
        let out = pdf::render(&src, &marks(&d, &values), Some(&format!("Document {}", d.id)), Some(&cert), Some(&spot)).map_err(No::internal)?;
        Ok((seal::lay_out(out).map_err(No::internal)?, sealer))
    }).await.map_err(No::internal)??;
    let stamp = ctx.timestamp_url().map(|url| move |hash| async move { seal::ask_timestamp(&url, hash).await });
    let done = seal::seal(&sealer, laid, stamp).await.map_err(No::internal)?;
    if let Some(e) = &done.timestamp_error {
        tracing::warn!(error = %e, verdict = "signature_timestamp_missing", measured = true, n_considered = 1, "a document was sealed with no trusted time");
    }
    let sha = store::put_file(&ctx.home, &done.bytes)?;
    let info = SealInfo { certificate: sealer.fingerprint(), own_certificate: sealer.own_certificate, timestamp: done.timestamp, timestamp_error: done.timestamp_error };
    let mailed = !ctx.mailer.accounts().is_empty();
    let (d, ()) = store::change(&ctx.store, &ctx.keys, &id, move |c, d, log| {
        if d.status != Status::Finishing {
            return Ok(());
        }
        d.status = Status::Completed;
        d.finished_at = Some(store::now());
        log.add(&Who::amux(), "completed", "", json!({ "sha256": sha, "seal": info.certificate, "timestamp": info.timestamp }));
        (d.finished, d.seal) = (Some(sha), Some(info));
        if mailed { mail::queue_all(c, d, "completed", |_| true) } else { Ok(()) }
    }).await?;
    tracing::info!(id = %d.id, signers = d.signers.len(), verdict = "signature_completed", measured = true, n_considered = 1, "a document was signed by everyone and sealed");
    Ok(())
}
