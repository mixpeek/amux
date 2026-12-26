//! Signatures: send a PDF to people and have them sign it, on any host amux runs on
//! (docs/design/signatures.md).
//!
//! - This file: the sender's side, `/api/signatures`.
//! - `ceremony`: the signer's side, `/pub/sign`, reached with a link and a code.
//! - `store`: records, checksums and the history.
//! - `finish`: the finished PDF, reminders, expiry; the `signatures` job.
//! - `pdf`, `seal`: drawing on the document, and the digital signature over it.
//! - `mail`: what is emailed and how it leaves.
//!
//! WHO MAY SEND. A worker drafts: it can upload, add people, place fields and save
//! templates. A document that goes to anyone outside this organization is sent by a
//! person, the same line outbound email has. Voiding, reminding and changing a sent
//! document follow it too.
//!
//! WHO SEES WHAT. The owner and members of the whole workspace see every document. A
//! member who reaches only some workers gets here only when the owner allows it
//! (`AMUX_MEMBERS_MAY`), and then has the documents they started and the saved forms.

mod ceremony;
mod finish;
mod mail;
pub(crate) mod pdf;
pub(crate) mod seal;
mod store;

use super::static_files::shared_domains;
use super::AppState;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path as AxPath, Query, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use store::{Doc, Field, Keys, Person, Signer, State as SignerState, Status, Template, Verify, Who};

pub(crate) use finish::spawn;

/// A refusal: what to answer, a code for programs and a sentence for people.
#[derive(Debug, Clone, PartialEq)]
pub struct No {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}
pub type Res<T> = Result<T, No>;

impl No {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> No {
        No { status, code, message: message.into() }
    }
    pub fn bad(code: &'static str, message: impl Into<String>) -> No {
        No::new(StatusCode::UNPROCESSABLE_ENTITY, code, message)
    }
    pub fn internal(e: impl std::fmt::Display) -> No {
        tracing::warn!(error = %e, verdict = "signature_internal", measured = true, n_considered = 1, "a signature request failed");
        No::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", format!("Something went wrong: {e}"))
    }
}
impl From<rusqlite::Error> for No {
    fn from(e: rusqlite::Error) -> No {
        No::internal(e)
    }
}
impl IntoResponse for No {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message, "code": self.code }))).into_response()
    }
}

// ---------------------------------------------------------------------------
// What every part shares
// ---------------------------------------------------------------------------

/// Where this amux keeps signatures and how it sends mail.
#[derive(Clone)]
pub struct Ctx {
    pub home: PathBuf,
    pub store: crate::db::SharedStore,
    pub keys: Keys,
    pub mailer: Arc<dyn mail::Mailer>,
}

/// The parts of [`Ctx`] that are fixed when the router is made.
#[derive(Clone)]
pub struct Parts {
    pub home: PathBuf,
    pub mailer: Arc<dyn mail::Mailer>,
}

impl Parts {
    pub fn live() -> Parts {
        let client = Arc::new(crate::integrations::email::GmailClient::new_default());
        Parts { home: crate::config::amux_home(), mailer: Arc::new(mail::Live(client)) }
    }
    fn ctx(&self, store: &crate::db::SharedStore) -> Res<Ctx> {
        Ok(Ctx { home: self.home.clone(), store: store.clone(), keys: Keys::load(&self.home).map_err(No::internal)?, mailer: self.mailer.clone() })
    }
}

/// Whether a signer outside this network can open a link here.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Reach {
    Public,
    /// A name or address only some networks can reach.
    Private,
    None,
}

fn reach(url: &str) -> Reach {
    let host = url.split("://").nth(1).unwrap_or("").split('/').next().unwrap_or("");
    let host = if host.starts_with('[') { host.split(']').next().unwrap_or("").trim_start_matches('[') } else { host.split(':').next().unwrap_or("") }.to_ascii_lowercase();
    if host.is_empty() {
        return Reach::None;
    }
    let private = match host.parse::<IpAddr>() {
        // 100.64.0.0/10 is what Tailscale and carrier networks use.
        Ok(IpAddr::V4(v)) => v.is_private() || v.is_loopback() || v.is_link_local() || v.is_unspecified() || (v.octets()[0] == 100 && v.octets()[1] & 0xC0 == 64),
        Ok(IpAddr::V6(v)) => v.is_loopback() || v.is_unspecified() || v.segments()[0] & 0xFE00 == 0xFC00 || v.segments()[0] & 0xFFC0 == 0xFE80,
        Err(_) => !host.contains('.') || [".local", ".lan", ".internal", ".home", ".localhost", ".ts.net"].iter().any(|s| host.ends_with(s)),
    };
    if private { Reach::Private } else { Reach::Public }
}

impl Ctx {
    fn set(&self, key: &str) -> Option<String> {
        super::settings::effective_env(&self.home, key).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
    }
    /// The organization's name, on emails, the signing page and the seal.
    pub fn org(&self) -> String {
        self.set("AMUX_SIGN_ORG").unwrap_or_default()
    }
    /// The address signers open: its own setting, else its domain, else where the owner opens amux.
    pub fn base(&self) -> Option<String> {
        self.set("AMUX_SIGN_URL").or_else(|| shared_domains::live(&self.home, shared_domains::SIGNATURES).map(|(u, _)| u)).or_else(|| super::static_files::public_links::public_url(&self.home)).map(|u| u.trim_end_matches('/').to_string())
    }
    pub fn link(&self, d: &Doc, s: &Signer) -> String {
        format!("{}/pub/sign/#{}", self.base().unwrap_or_default(), self.keys.link(&d.id, s))
    }
    /// The account to send from when the sender did not choose one.
    fn usual_from(&self) -> Option<String> {
        let has = self.mailer.accounts();
        self.set("AMUX_SIGN_FROM").filter(|w| has.iter().any(|a| a.eq_ignore_ascii_case(w))).or_else(|| self.mailer.usual())
    }
    /// The account a document's email leaves from.
    pub fn from(&self, d: &Doc) -> Result<String, String> {
        let has = self.mailer.accounts();
        if has.is_empty() {
            return Err("This amux has no email account to send from. Add one in Signatures settings.".into());
        }
        has.into_iter().find(|a| a.eq_ignore_ascii_case(&d.sender.email)).or_else(|| self.usual_from())
            .ok_or_else(|| "Choose the address this is sent from.".into())
    }
    pub fn timestamp_url(&self) -> Option<String> {
        let v = self.set("AMUX_SIGN_TIMESTAMP_URL").unwrap_or_else(|| "http://timestamp.digicert.com".into());
        (!v.eq_ignore_ascii_case("off")).then_some(v)
    }
    pub fn sealer(&self) -> Result<seal::Sealer, String> {
        seal::Sealer::load(&self.home, &self.org(), self.set("AMUX_SIGN_SEAL_KEY").as_deref(), self.set("AMUX_SIGN_SEAL_CERT").as_deref())
    }
    /// Send queued mail and finish signed documents now, in the background. The
    /// job does the same every minute, so losing this costs a minute.
    pub fn nudge(&self) {
        let ctx = self.clone();
        tokio::spawn(async move { finish::tick(&ctx).await });
    }
}

type Peer = Option<Extension<ConnectInfo<SocketAddr>>>;

/// The caller's address. Behind this machine's own reverse proxy it is the last one
/// the proxy recorded: earlier ones are whatever the caller claimed.
pub(crate) fn client_ip(headers: &HeaderMap, peer: &Peer) -> String {
    let peer = peer.as_ref().map(|Extension(ConnectInfo(a))| a.ip().to_canonical());
    if peer.is_none_or(|p| p.is_loopback()) {
        let last = headers.get_all("x-forwarded-for").iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).map(str::trim).rfind(|v| !v.is_empty());
        if let Some(ip) = last.and_then(|v| v.parse::<IpAddr>().ok()) {
            return ip.to_canonical().to_string();
        }
    }
    peer.map(|p| p.to_string()).unwrap_or_default()
}

fn agent(headers: &HeaderMap) -> String {
    headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("").chars().filter(|c| !c.is_control()).take(300).collect()
}

/// The sender's side: who this is, and whether it is a person.
struct Caller {
    who: Who,
    worker: Option<String>,
}

fn caller(ctx: &Ctx, headers: &HeaderMap, peer: &Peer) -> Caller {
    let worker = (!super::standing_approvals::is_owner_request(headers) && !super::org::is_verified_local_member(headers))
        .then(|| super::email::hdr_lane(headers).unwrap_or_else(|| "unattributed".into()));
    let actor = match &worker {
        Some(w) => format!("worker:{w}"),
        None => {
            let a = super::ledger::principal(&ctx.home, headers).actor;
            if a == "anonymous" { "owner".into() } else { a }
        }
    };
    Caller { who: Who { actor, ip: client_ip(headers, peer), agent: agent(headers) }, worker }
}

impl Caller {
    /// A worker may act on a document that stays inside the organization. One that
    /// reaches anyone else waits for a person.
    fn may_send(&self, ctx: &Ctx, d: &Doc) -> Res<()> {
        let Some(w) = &self.worker else { return Ok(()) };
        let to = d.signers.iter().map(|s| s.email.as_str()).chain(d.cc.iter().map(|p| p.email.as_str())).collect::<Vec<_>>().join(",");
        let outside = super::email_approval::external_recipients(&to, &super::email_approval::internal_domains(&ctx.home), &ctx.mailer.accounts());
        if !outside.is_empty() {
            tracing::info!(worker = %w, n = outside.len(), verdict = "signature_send_needs_person", measured = true, n_considered = d.signers.len(), "a worker's document waits for a person to send it");
            return Err(No::new(StatusCode::FORBIDDEN, "person_sends",
                format!("This document goes to {}, outside your organization, so a person sends it. It is saved: they can check it and press Send in Craft > Signatures.", outside.join(", "))));
        }
        let from = ctx.from(d).unwrap_or_default();
        super::email::gmail_scope_check(&ctx.home, w, &from).map(|_| ())
            .map_err(|v| No::new(StatusCode::FORBIDDEN, "connector_scope", v["error"].as_str().unwrap_or("This worker may not send from that account.").to_string()))
    }
    fn person(&self, what: &str) -> Res<()> {
        match self.worker {
            None => Ok(()),
            Some(_) => Err(No::new(StatusCode::FORBIDDEN, "person_only", format!("{what} is for a person signed in to amux."))),
        }
    }
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

/// The signer's side alone, for a domain of its own (shared_domains.rs).
pub(crate) fn public_routes() -> Router<AppState> {
    ceremony::routes().layer(Extension(Parts::live()))
}

pub fn routes(parts: Parts) -> Router<AppState> {
    let up = DefaultBodyLimit::max(pdf::MAX_BYTES + 64 * 1024);
    let sender = Router::new()
        .route("/", get(list).post(create).layer(up))
        .route("/config", get(config).put(set_config))
        .route("/config/test", post(test_mail))
        .route("/templates", get(list_templates))
        .route("/templates/{id}", axum::routing::delete(delete_template))
        .route("/{id}", get(detail).patch(update).delete(remove))
        .route("/{id}/source", get(source))
        .route("/{id}/finished", get(finished))
        .route("/{id}/audit", get(audit))
        .route("/{id}/send", post(send))
        .route("/{id}/void", post(void))
        .route("/{id}/remind", post(remind))
        .route("/{id}/copy", post(copy))
        .route("/{id}/template", post(save_template))
        .route("/{id}/signers/{signer}", post(change_signer))
        .route("/{id}/signers/{signer}/link", post(signer_link));
    Router::new().nest("/api/signatures", sender).merge(ceremony::routes()).layer(Extension(parts))
}

/// The member behind a request, if they have only their own documents here.
fn own_only(headers: &HeaderMap) -> Option<String> {
    let scope = super::org::local_member_scope(headers)?;
    // No name is still limited: it matches nobody's documents.
    (!scope.is_global()).then(|| super::org::local_member_actor(headers).unwrap_or("member:").to_string())
}

/// Whether a member who reaches only some workers may ask for this (org.rs asks, before any
/// handler runs). A route not named here is refused, and so is a document they did not start.
pub(crate) fn member_may(st: &AppState, home: &std::path::Path, headers: &HeaderMap, method: &Method, path: &str) -> bool {
    let Some(me) = own_only(headers) else { return true };
    let rest = path.strip_prefix("/api/signatures").unwrap_or("").trim_matches('/');
    match rest.split('/').collect::<Vec<_>>()[..] {
        [""] => matches!(*method, Method::GET | Method::POST),
        ["config"] | ["templates"] => *method == Method::GET,
        ["config" | "templates", ..] => false,
        [id, ..] => {
            let mine = Keys::load(home).ok().zip(st.store.read().ok()).and_then(|(k, c)| store::load(&c, &k, id).ok()).is_some_and(|d| d.created_by == me);
            if !mine {
                tracing::warn!(document = %id, by = %me, verdict = "signature_not_theirs", measured = true, n_considered = 1, "a member asked for a document they did not start");
            }
            mine
        }
        [] => false,
    }
}

/// One document as an artifact (artifact_address.rs). People by name only: an app
/// that shows it has no use for their addresses.
fn artifact_of(d: &Doc) -> Value {
    let signed = d.signers.iter().filter(|s| s.state == store::State::Signed).count();
    let mut facts = vec![json!(["Status", d.status.name()])];
    facts.extend(d.signers.iter().map(|s| json!([s.name, s.state])));
    json!({
        "address": format!("signatures:{}", d.id), "kind": "signature", "name": d.title, "modified": d.updated_at, "size": d.source_bytes,
        "sub": format!("{}, {signed} of {} signed", d.status.name(), d.signers.len()), "facts": facts,
        "src": format!("/api/signatures/{}/{}", d.id, if d.finished.is_some() { "finished" } else { "source" }),
        "href": format!("/?via=link#view=craft&open=signatures&item={}", d.id), "open": {"app": "signatures", "item": d.id},
    })
}

pub(crate) async fn artifacts(st: &AppState) -> Res<Vec<Value>> {
    // Reading a document needs this amux's key, which is made on first use:
    // not for someone who never opened Signatures.
    if store::read(&st.store, |c| Ok(c.query_row("SELECT COUNT(*) FROM sig_docs", [], |r| r.get::<_, i64>(0))?)).await? == 0 {
        return Ok(vec![]);
    }
    let k = Keys::load(&crate::config::amux_home()).map_err(No::internal)?;
    let (docs, _) = store::read(&st.store, move |c| store::list(c, &k, 1000)).await?;
    Ok(docs.iter().map(artifact_of).collect())
}

async fn artifact_doc(st: &AppState, id: String) -> Res<Doc> {
    let k = Keys::load(&crate::config::amux_home()).map_err(No::internal)?;
    store::read(&st.store, move |c| store::load(c, &k, &id)).await
}

pub(crate) async fn artifact(st: &AppState, id: String) -> Res<Value> {
    Ok(artifact_of(&artifact_doc(st, id).await?))
}

pub(crate) async fn artifact_pdf(st: &AppState, id: String) -> Res<Vec<u8>> {
    let d = artifact_doc(st, id).await?;
    store::get_file(&crate::config::amux_home(), d.finished.as_ref().unwrap_or(&d.source))
}

fn view(d: &Doc) -> Value {
    let mut v = json!(d);
    if let Some(a) = v["signers"].as_array_mut() {
        for s in a {
            s["has_passcode"] = json!(s["passcode"].is_string());
            if let Some(o) = s.as_object_mut() {
                o.remove("passcode");
            }
        }
    }
    v
}

async fn list(State(st): State<AppState>, Extension(p): Extension<Parts>, headers: HeaderMap) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    let k = ctx.keys.clone();
    let (mut docs, mut unreadable) = store::read(&st.store, move |c| store::list(c, &k, 1000)).await?;
    if let Some(me) = own_only(&headers) {
        docs.retain(|d| d.created_by == me);
        unreadable = Default::default();
    }
    let rows: Vec<Value> = docs.iter().map(|d| json!({
        "id": d.id, "title": d.title, "status": d.status, "updated_at": d.updated_at, "sent_at": d.sent_at, "finished_at": d.finished_at,
        "expires_at": d.expires_at, "created_by": d.created_by, "sender": d.sender,
        "signers": d.signers.iter().map(|s| json!({"name": s.name, "email": s.email, "state": s.state})).collect::<Vec<_>>(),
    })).collect();
    Ok(Json(json!({ "documents": rows, "unreadable": unreadable })).into_response())
}

/// Every document starts as a draft.
fn draft(title: &str, source: String, name: &str, bytes: usize, pages: &[pdf::Page], who: &Who, sender: Person) -> Doc {
    let t = store::now();
    Doc {
        id: ulid::Ulid::new().to_string().to_lowercase(), title: title.into(), message: String::new(), status: Status::Draft, sender,
        created_by: who.actor.clone(), sent_by: String::new(), created_at: t, updated_at: t, sent_at: None, finished_at: None,
        expire_days: 30, expires_at: None, remind_days: 3, in_order: true, source, source_name: name.into(), source_bytes: bytes as u64,
        pages: pages.iter().map(|p| (p.width, p.height)).collect(), signers: vec![], cc: vec![], fields: vec![], reason: String::new(),
        finished: None, seal: None, events: 0, head: String::new(),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Start {
    name: String,
    title: String,
    /// A PDF on this machine.
    path: String,
    template: String,
}

/// Start a document: a PDF as the body, or JSON naming a file or a template.
async fn create(State(st): State<AppState>, Extension(p): Extension<Parts>, Query(q): Query<Start>, peer: Peer, headers: HeaderMap, body: Bytes) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    let me = caller(&ctx, &headers, &peer);
    let is_json = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("application/json"));
    let (from, bytes) = if is_json {
        let f: Start = serde_json::from_slice(&body).map_err(|e| No::bad("bad_json", e.to_string()))?;
        if f.template.is_empty() && f.path.is_empty() {
            return Err(No::bad("no_document", "Choose a PDF."));
        }
        // A file on this machine may be anybody's: a member uploads theirs.
        if !f.path.is_empty() && own_only(&headers).is_some() {
            return Err(No::new(StatusCode::FORBIDDEN, "upload_it", "Choose the PDF from your own computer."));
        }
        let b = if f.template.is_empty() {
            let meta = tokio::fs::metadata(&f.path).await.map_err(|e| No::bad("no_file", format!("{} could not be read: {e}", f.path)))?;
            if !meta.is_file() || meta.len() > pdf::MAX_BYTES as u64 {
                return Err(No::bad("bad_file", format!("{} is not a PDF of {} MB or less.", f.path, pdf::MAX_BYTES >> 20)));
            }
            tokio::fs::read(&f.path).await.map_err(|e| No::bad("no_file", format!("{} could not be read: {e}", f.path)))?
        } else {
            vec![]
        };
        (f, b)
    } else {
        (q, body.to_vec())
    };
    let mailbox = ctx.usual_from().unwrap_or_default();
    let sender = Person { name: ctx.set("AMUX_SIGN_SENDER").unwrap_or_default(), email: mailbox };
    let k = ctx.keys.clone();
    if !from.template.is_empty() {
        let (id, title) = (from.template, from.title);
        let who = me.who.clone();
        let d = store::write(&st.store, move |c| {
            let t = store::templates(c, &k)?.into_iter().find(|t| t.id == id).ok_or_else(|| No::new(StatusCode::NOT_FOUND, "no_template", "There is no such template."))?;
            let mut d = t.doc;
            let blank = draft("", String::new(), "", 0, &[], &who, sender);
            (d.id, d.created_by, d.created_at, d.sender) = (blank.id, blank.created_by, blank.created_at, blank.sender);
            d.title = if title.trim().is_empty() { t.name.clone() } else { title.trim().into() };
            let mut log = store::Log::default();
            log.add(&who, "created", "", json!({ "template": t.name, "sha256": d.source }));
            store::put(c, &k, &mut d, log)?;
            Ok(d)
        }).await?;
        return Ok((StatusCode::CREATED, Json(view(&d))).into_response());
    }
    let name = [&from.name, &from.path].into_iter().find(|s| !s.is_empty()).map(|s| s.rsplit('/').next().unwrap_or(s).to_string()).unwrap_or_else(|| "document.pdf".into());
    let title = [from.title.trim(), name.trim_end_matches(".pdf").trim_end_matches(".PDF").trim()].into_iter().find(|s| !s.is_empty()).unwrap_or("Untitled").chars().take(200).collect::<String>();
    let home = ctx.home.clone();
    let (sha, info, n) = tokio::task::spawn_blocking(move || {
        let info = pdf::open(&bytes).map_err(|e| No::bad("bad_pdf", e))?.1;
        if info.signed {
            return Err(No::bad("already_signed", "This PDF already carries a digital signature. Adding to it would break that signature, so use the original, unsigned file."));
        }
        store::put_file(&home, &bytes).map(|sha| (sha, info, bytes.len()))
    }).await.map_err(No::internal)??;
    let mut d = draft(&title, sha, &name, n, &info.pages, &me.who, sender);
    let who = me.who;
    let d = store::write(&st.store, move |c| {
        let mut log = store::Log::default();
        log.add(&who, "created", "", json!({ "file": d.source_name, "sha256": d.source, "pages": d.pages.len() }));
        store::put(c, &k, &mut d, log)?;
        Ok(d)
    }).await?;
    Ok((StatusCode::CREATED, Json(view(&d))).into_response())
}

async fn detail(State(st): State<AppState>, Extension(p): Extension<Parts>, AxPath(id): AxPath<String>) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    let k = ctx.keys.clone();
    let (d, events, whole, mail) = store::read(&st.store, move |c| {
        let d = store::load(c, &k, &id)?;
        let (e, whole) = store::history(c, &k, &d)?;
        let m = mail::problems(c, &id)?;
        Ok((d, e, whole, m))
    }).await?;
    let mut v = view(&d);
    v["history"] = json!(events);
    v["history_whole"] = json!(whole);
    v["mail_problems"] = json!(mail);
    Ok(Json(v).into_response())
}

#[derive(Deserialize)]
struct Edit {
    title: Option<String>,
    message: Option<String>,
    sender: Option<Person>,
    signers: Option<Vec<EditSigner>>,
    cc: Option<Vec<Person>>,
    fields: Option<Vec<Field>>,
    in_order: Option<bool>,
    expire_days: Option<u32>,
    remind_days: Option<u32>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct EditSigner {
    id: String,
    name: Option<String>,
    email: Option<String>,
    role: Option<String>,
    verify: Option<Verify>,
    passcode: Option<String>,
}

fn line(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(max).collect()
}

pub(crate) fn email_ok(s: &str) -> bool {
    let Some((user, host)) = s.split_once('@') else { return false };
    !user.is_empty() && s.len() <= 254 && host.contains('.') && !host.starts_with('.') && !host.ends_with('.')
        && s.chars().all(|c| !c.is_whitespace() && !c.is_control() && !"<>(),;:\\\"[]".contains(c)) && !host.contains('@')
}

impl EditSigner {
    fn onto(&self, k: &Keys, doc: &str, s: &mut Signer) -> Res<()> {
        if let Some(n) = &self.name { s.name = line(n, 120); }
        if let Some(e) = &self.email { s.email = line(e, 254); }
        if let Some(r) = &self.role { s.role = line(r, 60); }
        if let Some(v) = self.verify { s.verify = v; }
        if let Some(p) = self.passcode.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            if p.chars().count() < 6 {
                return Err(No::bad("short_passcode", "A passcode needs at least 6 characters."));
            }
            s.passcode = Some(k.tag("passcodes", &[doc, &s.id, p]));
        }
        Ok(())
    }
}

async fn update(State(st): State<AppState>, Extension(p): Extension<Parts>, AxPath(id): AxPath<String>, headers: HeaderMap, Json(e): Json<Edit>) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    // Which mailboxes are connected is the owner's to know, and so is sending from another one.
    if let (Some(_), Some(s)) = (own_only(&headers), &e.sender) {
        let usual = ctx.usual_from().unwrap_or_default();
        if !s.email.trim().eq_ignore_ascii_case(&usual) && ctx.mailer.accounts().iter().any(|a| a.eq_ignore_ascii_case(s.email.trim())) {
            return Err(No::new(StatusCode::FORBIDDEN, "not_your_mailbox", "Documents are sent from the address set for everyone here."));
        }
    }
    let k = ctx.keys.clone();
    let (d, ()) = store::change(&st.store, &ctx.keys, &id, move |_, d, _| {
        d.must_be(Status::Draft, "edited")?;
        if let Some(t) = &e.title { d.title = line(t, 200); }
        if let Some(m) = &e.message { d.message = m.chars().filter(|c| *c == '\n' || !c.is_control()).take(2000).collect(); }
        if let Some(s) = &e.sender { d.sender = Person { name: line(&s.name, 120), email: line(&s.email, 254) }; }
        if let Some(v) = e.in_order { d.in_order = v; }
        if let Some(v) = e.expire_days { d.expire_days = v.min(365); }
        if let Some(v) = e.remind_days { d.remind_days = v.min(60); }
        if let Some(cc) = &e.cc {
            d.cc = cc.iter().take(20).map(|p| Person { name: line(&p.name, 120), email: line(&p.email, 254) }).filter(|p| !p.email.is_empty()).collect();
        }
        if let Some(list) = &e.signers {
            if list.len() > store::MAX_SIGNERS {
                return Err(No::bad("too_many_signers", format!("A document can have {} signers.", store::MAX_SIGNERS)));
            }
            let mut out: Vec<Signer> = vec![];
            for s in list {
                if s.id.is_empty() || s.id.len() > 8 || !s.id.bytes().all(|b| b.is_ascii_alphanumeric()) || out.iter().any(|o| o.id == s.id) {
                    return Err(No::bad("bad_signer", "Each signer needs an id of its own, 1 to 8 letters or digits."));
                }
                let mut have = d.signer(&s.id).cloned().unwrap_or_else(|| Signer { id: s.id.clone(), ..Signer::default() });
                s.onto(&k, &d.id, &mut have)?;
                out.push(have);
            }
            d.signers = out;
            let ids: Vec<String> = d.signers.iter().map(|s| s.id.clone()).collect();
            d.fields.retain(|f| ids.contains(&f.signer));
        }
        if let Some(f) = &e.fields {
            d.fields = checked_fields(d, f)?;
        }
        Ok(())
    }).await?;
    Ok(Json(view(&d)).into_response())
}

fn checked_fields(d: &Doc, given: &[Field]) -> Res<Vec<Field>> {
    if given.len() > store::MAX_FIELDS {
        return Err(No::bad("too_many_fields", format!("A document can have {} fields.", store::MAX_FIELDS)));
    }
    let mut ids = std::collections::HashSet::new();
    given.iter().map(|f| {
        let mut f = f.clone();
        f.label = line(&f.label, 100);
        if f.id.is_empty() || f.id.len() > 40 || !f.id.bytes().all(|b| b.is_ascii_alphanumeric()) || !ids.insert(f.id.clone()) {
            return Err(No::bad("bad_field", "Each field needs an id of its own."));
        }
        if d.signer(&f.signer).is_none() {
            return Err(No::bad("bad_field", "A field belongs to nobody on this document."));
        }
        let (w, h) = *d.pages.get((f.at.page as usize).wrapping_sub(1)).ok_or_else(|| No::bad("bad_field", "A field is on a page this document doesn't have."))?;
        let a = f.at;
        if ![a.x, a.y, a.w, a.h].iter().all(|n| n.is_finite()) || a.w < 6.0 || a.h < 6.0 || a.x < -1.0 || a.y < -1.0 || a.x + a.w > w + 1.0 || a.y + a.h > h + 1.0 {
            return Err(No::bad("bad_field", "A field is off its page."));
        }
        Ok(f)
    }).collect()
}

/// Everything wrong with a document that is about to be sent, in one answer.
fn problems(ctx: &Ctx, d: &Doc) -> Vec<String> {
    let mut out = vec![];
    if d.title.is_empty() { out.push("Give the document a title.".to_string()); }
    if d.signers.is_empty() { out.push("Add someone to sign it.".into()); }
    let mail = !ctx.mailer.accounts().is_empty();
    for (i, s) in d.signers.iter().enumerate() {
        let who = if s.name.is_empty() { format!("Signer {}", i + 1) } else { s.name.clone() };
        if s.name.is_empty() { out.push(format!("{who} needs a name.")); }
        if !email_ok(&s.email) { out.push(format!("{who} needs an email address.")); }
        if s.verify == Verify::Passcode && s.passcode.is_none() { out.push(format!("{who} needs a passcode.")); }
        if s.verify == Verify::Email && !mail { out.push(format!("{who} can't be emailed a code: this amux has no email account. Give them a passcode, or add an account in settings.")); }
        if !d.fields.iter().any(|f| f.signer == s.id && f.kind == store::Kind::Signature && f.required) { out.push(format!("Place a signature field for {who}.")); }
    }
    for p in &d.cc {
        if !email_ok(&p.email) { out.push(format!("{} is not an email address.", p.email)); }
    }
    if let (true, Err(e)) = (mail, ctx.from(d)) { out.push(e); }
    if ctx.base().is_none() { out.push("This amux doesn't know its own web address yet. Set the signing address in settings.".into()); }
    out
}

/// Move whoever's turn it is to "sent" and queue their email.
fn invite_ready(c: &rusqlite::Connection, d: &mut Doc, mailed: bool) -> Res<()> {
    let ids: Vec<String> = d.signers.iter().filter(|s| s.state == SignerState::Waiting).map(|s| s.id.clone()).collect();
    for id in ids.into_iter().filter(|id| d.ready(id)).collect::<Vec<_>>() {
        let s = d.signer_mut(&id)?;
        s.state = SignerState::Sent;
        s.invited_at = Some(store::now());
        let to = s.email.clone();
        if mailed {
            mail::queue(c, d, "invite", &id, &to)?;
        }
    }
    Ok(())
}

async fn send(State(st): State<AppState>, Extension(p): Extension<Parts>, AxPath(id): AxPath<String>, peer: Peer, headers: HeaderMap) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    let me = caller(&ctx, &headers, &peer);
    let mailed = !ctx.mailer.accounts().is_empty();
    let ctx2 = ctx.clone();
    let (d, ()) = store::change(&st.store, &ctx.keys, &id, move |c, d, log| {
        d.must_be(Status::Draft, "sent")?;
        let wrong = problems(&ctx2, d);
        if !wrong.is_empty() {
            return Err(No::bad("not_ready", wrong.join(" ")));
        }
        me.may_send(&ctx2, d)?;
        // The file is read back now, while the sender can still act on a problem.
        store::get_file(&ctx2.home, &d.source)?;
        let t = store::now();
        d.status = Status::Sent;
        d.sent_at = Some(t);
        d.sent_by = me.who.actor.clone();
        d.expires_at = (d.expire_days > 0).then(|| t + d.expire_days as i64 * 86400);
        for s in &mut d.signers {
            s.link = 1;
        }
        log.add(&me.who, "sent", "", json!({ "to": d.signers.iter().map(|s| &s.email).collect::<Vec<_>>(), "sha256": d.source, "in_order": d.in_order }));
        invite_ready(c, d, mailed)
    }).await?;
    tracing::info!(id = %d.id, signers = d.signers.len(), mailed, by = %d.sent_by, verdict = "signature_sent", measured = true, n_considered = 1, "a document was sent to be signed");
    ctx.nudge();
    let mut v = view(&d);
    v["mailed"] = json!(mailed);
    Ok(Json(v).into_response())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Why {
    reason: String,
    signer: String,
    name: String,
}

async fn void(State(st): State<AppState>, Extension(p): Extension<Parts>, AxPath(id): AxPath<String>, peer: Peer, headers: HeaderMap, Json(w): Json<Why>) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    let me = caller(&ctx, &headers, &peer);
    let (ctx2, reason) = (ctx.clone(), line(&w.reason, 1000));
    let mailed = !ctx.mailer.accounts().is_empty();
    let (d, ()) = store::change(&st.store, &ctx.keys, &id, move |c, d, log| {
        d.must_be(Status::Sent, "cancelled")?;
        me.may_send(&ctx2, d)?;
        d.status = Status::Voided;
        d.finished_at = Some(store::now());
        d.reason = reason;
        log.add(&me.who, "voided", "", json!({ "reason": d.reason }));
        if mailed {
            // People it was never sent to have nothing to be told.
            mail::queue_all(c, d, "voided", |s| s.state != SignerState::Waiting)?;
        }
        Ok(())
    }).await?;
    ctx.nudge();
    Ok(Json(view(&d)).into_response())
}

async fn remind(State(st): State<AppState>, Extension(p): Extension<Parts>, AxPath(id): AxPath<String>, peer: Peer, headers: HeaderMap, Json(w): Json<Why>) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    ctx.mailer.accounts().first().ok_or_else(|| No::bad("no_mail", "This amux has no email account to send from. Copy the signer's link instead."))?;
    let me = caller(&ctx, &headers, &peer);
    let ctx2 = ctx.clone();
    let (d, n) = store::change(&st.store, &ctx.keys, &id, move |c, d, log| {
        d.must_be(Status::Sent, "chased")?;
        me.may_send(&ctx2, d)?;
        let t = store::now();
        let who: Vec<(String, String)> = d.signers.iter().filter(|s| (w.signer.is_empty() || s.id == w.signer) && matches!(s.state, SignerState::Sent | SignerState::Opened))
            .filter(|s| s.reminded_at.or(s.invited_at).is_none_or(|r| t - r >= 60)).map(|s| (s.id.clone(), s.email.clone())).collect();
        if who.is_empty() {
            return Err(No::new(StatusCode::TOO_MANY_REQUESTS, "just_emailed", "They were emailed less than a minute ago."));
        }
        for (sid, to) in &who {
            d.signer_mut(sid)?.reminded_at = Some(t);
            mail::queue(c, d, "reminder", sid, to)?;
            log.add(&me.who, "reminded", sid, json!({ "to": to }));
        }
        Ok(who.len())
    }).await?;
    ctx.nudge();
    let mut v = view(&d);
    v["reminded"] = json!(n);
    Ok(Json(v).into_response())
}

/// Correct a signer after sending, or replace a link that went to the wrong place.
/// Every earlier link and code of theirs stops working.
async fn change_signer(State(st): State<AppState>, Extension(p): Extension<Parts>, AxPath((id, sid)): AxPath<(String, String)>, peer: Peer, headers: HeaderMap, Json(e): Json<EditSigner>) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    let me = caller(&ctx, &headers, &peer);
    let (ctx2, k) = (ctx.clone(), ctx.keys.clone());
    let mailed = !ctx.mailer.accounts().is_empty();
    let (d, ()) = store::change(&st.store, &ctx.keys, &id, move |c, d, log| {
        d.must_be(Status::Sent, "changed")?;
        let doc = d.id.clone();
        let s = d.signer_mut(&sid)?;
        if s.state == SignerState::Signed {
            return Err(No::new(StatusCode::CONFLICT, "signed", format!("{} has already signed.", s.name)));
        }
        let before = json!({ "name": s.name, "email": s.email });
        e.onto(&k, &doc, s)?;
        if s.name.is_empty() || !email_ok(&s.email) {
            return Err(No::bad("bad_signer", "A signer needs a name and an email address."));
        }
        if s.verify == Verify::Passcode && s.passcode.is_none() {
            return Err(No::bad("no_passcode", "Set a passcode for them."));
        }
        if s.verify == Verify::Email && !mailed {
            return Err(No::bad("no_mail", "This amux has no email account to send a code from. Give them a passcode."));
        }
        s.link += 1;
        (s.opened_at, s.verified_at, s.reminded_at) = (None, None, None);
        let was = std::mem::take(&mut s.state);
        let after = json!({ "name": s.name, "email": s.email });
        me.may_send(&ctx2, d)?;
        c.execute("DELETE FROM sig_sessions WHERE doc_id=?1 AND link LIKE ?2", rusqlite::params![doc, format!("{sid}.%")])?;
        log.add(&me.who, if before == after { "new_link" } else { "changed" }, &sid, json!({ "from": before, "to": after }));
        if was != SignerState::Waiting { invite_ready(c, d, mailed) } else { Ok(()) }
    }).await?;
    ctx.nudge();
    Ok(Json(view(&d)).into_response())
}

/// A signer's own link, for a sender who hands it over another way.
async fn signer_link(State(st): State<AppState>, Extension(p): Extension<Parts>, AxPath((id, sid)): AxPath<(String, String)>, peer: Peer, headers: HeaderMap) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    let me = caller(&ctx, &headers, &peer);
    let ctx2 = ctx.clone();
    let (d, ()) = {
        let sid = sid.clone();
        store::change(&st.store, &ctx.keys, &id, move |_, d, log| {
            d.must_be(Status::Sent, "signed")?;
            me.may_send(&ctx2, d)?;
            d.signer_mut(&sid)?;
            log.add(&me.who, "link_copied", &sid, Value::Null);
            Ok(())
        }).await?
    };
    let s = d.signer(&sid).ok_or_else(|| No::internal("the signer is gone"))?;
    Ok(Json(json!({ "url": ctx.link(&d, s), "reach": reach(&ctx.base().unwrap_or_default()), "ready": d.ready(&sid) })).into_response())
}

/// A draft again, with the same file, people and fields.
async fn copy(State(st): State<AppState>, Extension(p): Extension<Parts>, AxPath(id): AxPath<String>, peer: Peer, headers: HeaderMap) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    let who = caller(&ctx, &headers, &peer).who;
    let k = ctx.keys.clone();
    let d = store::write(&st.store, move |c| {
        let old = store::load(c, &k, &id)?;
        let mut d = fresh(&old, &who);
        let mut log = store::Log::default();
        log.add(&who, "created", "", json!({ "copy_of": old.id, "sha256": d.source }));
        store::put(c, &k, &mut d, log)?;
        Ok(d)
    }).await?;
    Ok((StatusCode::CREATED, Json(view(&d))).into_response())
}

fn fresh(old: &Doc, who: &Who) -> Doc {
    let new = draft(&old.title, old.source.clone(), &old.source_name, old.source_bytes as usize, &[], who, old.sender.clone());
    Doc {
        pages: old.pages.clone(), message: old.message.clone(), expire_days: old.expire_days, remind_days: old.remind_days, in_order: old.in_order,
        cc: old.cc.clone(), fields: old.fields.clone(),
        // A passcode is tied to its document, so a copy needs a new one.
        signers: old.signers.iter().map(|s| Signer { id: s.id.clone(), name: s.name.clone(), email: s.email.clone(), role: s.role.clone(), verify: s.verify, ..Signer::default() }).collect(),
        ..new
    }
}

async fn save_template(State(st): State<AppState>, Extension(p): Extension<Parts>, AxPath(id): AxPath<String>, peer: Peer, headers: HeaderMap, Json(w): Json<Why>) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    let who = caller(&ctx, &headers, &peer).who;
    let k = ctx.keys.clone();
    let t = store::write(&st.store, move |c| {
        let old = store::load(c, &k, &id)?;
        let mut doc = fresh(&old, &who);
        doc.sender = Person::default();
        doc.cc = vec![];
        for (i, s) in doc.signers.iter_mut().enumerate() {
            if s.role.is_empty() {
                s.role = format!("Signer {}", i + 1);
            }
            (s.name, s.email) = (String::new(), String::new());
        }
        let name = [line(&w.name, 120), old.title.clone()].into_iter().find(|n| !n.is_empty()).unwrap_or_else(|| "Template".into());
        let t = Template { id: ulid::Ulid::new().to_string().to_lowercase(), name, created_by: who.actor.clone(), updated_at: store::now(), doc };
        store::put_template(c, &k, &t)?;
        Ok(t)
    }).await?;
    Ok((StatusCode::CREATED, Json(json!({ "id": t.id, "name": t.name }))).into_response())
}

async fn list_templates(State(st): State<AppState>, Extension(p): Extension<Parts>) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    let k = ctx.keys.clone();
    let t = store::read(&st.store, move |c| store::templates(c, &k)).await?;
    let rows: Vec<Value> = t.iter().map(|t| json!({ "id": t.id, "name": t.name, "updated_at": t.updated_at, "created_by": t.created_by,
        "pages": t.doc.pages.len(), "fields": t.doc.fields.len(), "roles": t.doc.signers.iter().map(|s| &s.role).collect::<Vec<_>>() })).collect();
    Ok(Json(json!({ "templates": rows })).into_response())
}

async fn delete_template(State(st): State<AppState>, AxPath(id): AxPath<String>) -> Res<Response> {
    let n = store::write(&st.store, move |c| Ok(c.execute("DELETE FROM sig_templates WHERE id=?1", [id])?)).await?;
    if n == 0 {
        return Err(No::new(StatusCode::NOT_FOUND, "no_template", "There is no such template."));
    }
    Ok(Json(json!({ "ok": true })).into_response())
}

/// Only a draft can be deleted: anything that was sent is a record.
async fn remove(State(st): State<AppState>, Extension(p): Extension<Parts>, AxPath(id): AxPath<String>) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    let k = ctx.keys.clone();
    store::write(&st.store, move |c| {
        store::load(c, &k, &id)?.must_be(Status::Draft, "deleted")?;
        c.execute("DELETE FROM sig_docs WHERE id=?1", [&id])?;
        c.execute("DELETE FROM sig_events WHERE doc_id=?1", [&id])?;
        Ok(())
    }).await?;
    Ok(Json(json!({ "ok": true })).into_response())
}

fn pdf_response(bytes: Vec<u8>, name: &str) -> Response {
    let ascii: String = name.chars().map(|c| if c.is_ascii() && c != '"' && c != '\\' { c } else { '_' }).collect();
    ([
        (header::CONTENT_TYPE, "application/pdf".to_string()),
        (header::CONTENT_DISPOSITION, format!("inline; filename=\"{ascii}\"")),
        (header::CACHE_CONTROL, "private, no-store".into()),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
    ], bytes).into_response()
}

async fn source(State(st): State<AppState>, Extension(p): Extension<Parts>, AxPath(id): AxPath<String>) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    let k = ctx.keys.clone();
    let d = store::read(&st.store, move |c| store::load(c, &k, &id)).await?;
    Ok(pdf_response(store::get_file(&ctx.home, &d.source)?, &d.source_name))
}

async fn finished(State(st): State<AppState>, Extension(p): Extension<Parts>, AxPath(id): AxPath<String>) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    let k = ctx.keys.clone();
    let d = store::read(&st.store, move |c| store::load(c, &k, &id)).await?;
    let sha = d.finished.as_ref().ok_or_else(|| No::new(StatusCode::NOT_FOUND, "not_finished", "This document is not finished yet."))?;
    Ok(pdf_response(store::get_file(&ctx.home, sha)?, &mail::file_name(&d, "signed")))
}

/// The whole record, for an auditor or a lawyer: the document, its history with a
/// verdict, and a fresh check of the finished file's seal.
async fn audit(State(st): State<AppState>, Extension(p): Extension<Parts>, AxPath(id): AxPath<String>) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    let k = ctx.keys.clone();
    let (d, events, whole) = store::read(&st.store, move |c| {
        let d = store::load(c, &k, &id)?;
        let (e, w) = store::history(c, &k, &d)?;
        Ok((d, e, w))
    }).await?;
    let seal = d.finished.as_ref().map(|sha| store::get_file(&ctx.home, sha).map(|b| seal::check(&b)));
    let mut v = json!({ "document": view(&d), "history": events, "history_whole": whole, "exported_at": store::now(),
        "consent": { "text": ceremony::CONSENT, "sha256": ceremony::consent_sha() } });
    match seal {
        Some(Ok(c)) => v["finished_file"] = json!({ "sha256": d.finished, "unchanged": true, "seal": c }),
        Some(Err(e)) => v["finished_file"] = json!({ "sha256": d.finished, "unchanged": false, "error": e.message }),
        None => {}
    }
    let name = format!("attachment; filename=\"{}-record.json\"", d.id);
    Ok(([(header::CONTENT_DISPOSITION, name)], Json(v)).into_response())
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// What the settings form reads and writes, by setting.
const SETTINGS: [(&str, &str); 10] = [
    ("org", "AMUX_SIGN_ORG"), ("url", "AMUX_SIGN_URL"), ("from", "AMUX_SIGN_FROM"), ("sender", "AMUX_SIGN_SENDER"), ("timestamp", "AMUX_SIGN_TIMESTAMP_URL"),
    ("smtp_host", "AMUX_SMTP_HOST"), ("smtp_port", "AMUX_SMTP_PORT"), ("smtp_user", "AMUX_SMTP_USER"), ("smtp_from", "AMUX_SMTP_FROM"), ("smtp_password", "AMUX_SMTP_PASSWORD"),
];

async fn config(State(st): State<AppState>, Extension(p): Extension<Parts>, headers: HeaderMap) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    let member = own_only(&headers).is_some();
    let mut set = serde_json::Map::new();
    for (name, key) in SETTINGS {
        // The password goes in and never comes out.
        let v = if member { json!("") } else if name == "smtp_password" { json!(ctx.set(key).is_some()) } else { json!(ctx.set(key).unwrap_or_default()) };
        set.insert(name.into(), v);
    }
    let base = ctx.base().unwrap_or_default();
    let ctx2 = ctx.clone();
    let seal = tokio::task::spawn_blocking(move || ctx2.sealer()).await.map_err(No::internal)?;
    let accounts = if member { ctx.usual_from().into_iter().collect() } else { ctx.mailer.accounts() };
    Ok(Json(json!({
        "settings": set, "url": base, "reach": reach(&base), "accounts": accounts, "usual_from": ctx.usual_from(),
        "timestamp": ctx.timestamp_url(),
        "seal": match &seal { Ok(s) => json!({ "certificate_sha256": s.fingerprint(), "own_certificate": s.own_certificate }), Err(e) => json!({ "error": e }) },
        "limits": { "bytes": pdf::MAX_BYTES, "pages": pdf::MAX_PAGES, "signers": store::MAX_SIGNERS },
    })).into_response())
}

async fn set_config(State(st): State<AppState>, Extension(p): Extension<Parts>, peer: Peer, headers: HeaderMap, Json(v): Json<serde_json::Map<String, Value>>) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    caller(&ctx, &headers, &peer).person("Changing Signatures settings")?;
    let mut to = vec![];
    for (name, key) in SETTINGS {
        let Some(val) = v.get(name).and_then(Value::as_str).map(str::trim) else { continue };
        if val.chars().any(char::is_control) || val.len() > 500 {
            return Err(No::bad("bad_setting", format!("{name} is not valid.")));
        }
        let ok = match name {
            "url" | "timestamp" => val.is_empty() || val == "off" && name == "timestamp" || val.starts_with("https://") || val.starts_with("http://"),
            "from" | "smtp_from" => val.is_empty() || email_ok(val),
            "smtp_port" => val.is_empty() || val.parse::<u16>().is_ok_and(|p| p > 0),
            _ => true,
        };
        if !ok {
            return Err(No::bad("bad_setting", match name {
                "url" => "The signing address starts with https://",
                "timestamp" => "The timestamp service is a web address, or off.",
                "smtp_port" => "The port is a number, such as 587.",
                _ => "That is not an email address.",
            }));
        }
        to.push((key, val.trim_end_matches('/')));
    }
    super::settings::set_server_env_keys(&ctx.home, &to).map_err(|e| No::internal(format!("the settings were not saved: {e}")))?;
    config(State(st), Extension(p), headers).await
}

async fn test_mail(State(st): State<AppState>, Extension(p): Extension<Parts>, peer: Peer, headers: HeaderMap) -> Res<Response> {
    let ctx = p.ctx(&st.store)?;
    caller(&ctx, &headers, &peer).person("Sending a test email")?;
    let from = ctx.usual_from().ok_or_else(|| No::bad("no_mail", "Choose the address to send from first."))?;
    let m = mail::Mail { from: from.clone(), to: from.clone(), subject: "Signatures can send email".into(), plain: "This is a test from Signatures. Signers will get their documents from this address.".into(),
        html: "<p>This is a test from Signatures. Signers will get their documents from this address.</p>".into(), ..mail::Mail::default() };
    ctx.mailer.send(&m).await.map_err(|e| No::new(StatusCode::BAD_GATEWAY, "mail_failed", format!("It did not send: {e}")))?;
    Ok(Json(json!({ "sent_to": from })).into_response())
}

#[cfg(test)]
mod tests;
