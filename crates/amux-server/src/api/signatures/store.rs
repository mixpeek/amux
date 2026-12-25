//! Signature records: documents, what each signer filled in, and the history.
//!
//! Every row carries a keyed checksum. A row changed outside this code (someone
//! editing the database, a bad restore) is refused, never shown or signed. The
//! history is a chain: each entry's checksum covers the one before it, and the
//! document holds how many there are and the last one, so a removed or rewritten
//! entry shows.
//!
//! The key is `~/.amux/signatures/mac.key`, made on first use. Someone who can
//! read that file can also forge records: it protects against changes to the
//! database, and the sealed PDF (seal.rs) is the proof that leaves this machine.

use super::{pdf, seal, No, Res};
use axum::http::StatusCode;
use base64::Engine;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const MAX_SIGNERS: usize = 20;
pub const MAX_FIELDS: usize = 500;
pub const MAX_TEXT: usize = 500;

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Draft,
    Sent,
    /// Everyone signed; the finished PDF is being made.
    Finishing,
    Completed,
    Declined,
    Voided,
    Expired,
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Status::Draft => "draft",
            Status::Sent => "sent",
            Status::Finishing => "finishing",
            Status::Completed => "completed",
            Status::Declined => "declined",
            Status::Voided => "voided",
            Status::Expired => "expired",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Not their turn, or the document has not been sent.
    #[default]
    Waiting,
    Sent,
    Opened,
    Signed,
    Declined,
}

/// How a signer proves they are the person the document was sent to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verify {
    /// A code emailed to their address.
    #[default]
    Email,
    /// A passcode the sender gives them another way.
    Passcode,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Signer {
    /// `1`, `2`, ... Fixed for the life of the document; fields point at it.
    pub id: String,
    pub name: String,
    pub email: String,
    /// What they are to this document: "Customer", "Witness".
    pub role: String,
    pub verify: Verify,
    /// A keyed hash of the passcode, never the passcode.
    pub passcode: Option<String>,
    pub state: State,
    /// Raised to make every earlier link stop working.
    pub link: u32,
    pub invited_at: Option<i64>,
    pub opened_at: Option<i64>,
    pub verified_at: Option<i64>,
    pub signed_at: Option<i64>,
    /// The name they typed, beside the address that was verified.
    pub signed_name: Option<String>,
    pub ip: Option<String>,
    pub agent: Option<String>,
    pub reminded_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Person {
    pub name: String,
    pub email: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Signature,
    Initials,
    Name,
    /// The day they sign, filled in by the server.
    Date,
    Title,
    Company,
    Text,
    Checkbox,
}

impl Kind {
    pub fn is_picture(self) -> bool {
        matches!(self, Kind::Signature | Kind::Initials)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Field {
    pub id: String,
    pub kind: Kind,
    /// A signer's id.
    pub signer: String,
    #[serde(flatten)]
    pub at: pdf::Place,
    #[serde(default = "yes")]
    pub required: bool,
    #[serde(default)]
    pub label: String,
}
fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SealInfo {
    /// SHA-256 of the seal's certificate.
    pub certificate: String,
    pub own_certificate: bool,
    /// The time a timestamp authority put on it.
    pub timestamp: Option<String>,
    pub timestamp_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Doc {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub message: String,
    pub status: Status,
    pub sender: Person,
    /// Who made the draft and who sent it, as the server verified them.
    pub created_by: String,
    #[serde(default)]
    pub sent_by: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub sent_at: Option<i64>,
    pub finished_at: Option<i64>,
    /// Days from sending until it can no longer be signed. 0 is never.
    pub expire_days: u32,
    pub expires_at: Option<i64>,
    /// Days between reminders. 0 is none.
    pub remind_days: u32,
    /// Signers sign one after another, in the order listed.
    pub in_order: bool,
    /// SHA-256 of the PDF being signed: its file name on disk.
    pub source: String,
    pub source_name: String,
    pub source_bytes: u64,
    pub pages: Vec<(f32, f32)>,
    pub signers: Vec<Signer>,
    #[serde(default)]
    pub cc: Vec<Person>,
    #[serde(default)]
    pub fields: Vec<Field>,
    /// Why it was declined or voided.
    #[serde(default)]
    pub reason: String,
    /// SHA-256 of the finished PDF.
    pub finished: Option<String>,
    pub seal: Option<SealInfo>,
    /// The history: how many entries, and the last one's checksum.
    #[serde(default)]
    pub events: i64,
    #[serde(default)]
    pub head: String,
}

impl Doc {
    pub fn signer(&self, id: &str) -> Option<&Signer> {
        self.signers.iter().find(|s| s.id == id)
    }
    pub fn signer_mut(&mut self, id: &str) -> Res<&mut Signer> {
        self.signers.iter_mut().find(|s| s.id == id).ok_or_else(|| No::new(StatusCode::NOT_FOUND, "no_signer", "That signer is not on this document."))
    }
    /// Whether it is this signer's turn.
    pub fn ready(&self, id: &str) -> bool {
        !self.in_order || self.signers.iter().take_while(|s| s.id != id).all(|s| s.state == State::Signed)
    }
    pub fn all_signed(&self) -> bool {
        self.signers.iter().all(|s| s.state == State::Signed)
    }
    pub fn must_be(&self, want: Status, doing: &str) -> Res<()> {
        if self.status == want {
            return Ok(());
        }
        Err(No::new(StatusCode::CONFLICT, "wrong_status", format!("This document is {}, so it can't be {doing}.", self.status.name())))
    }
}

/// One thing that happened, as it is stored and exported.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Event {
    pub seq: i64,
    pub at: i64,
    /// created | updated | sent | delivered | bounced | opened | code_sent |
    /// verified | wrong_code | signed | declined | voided | reminded | changed |
    /// new_link | completed | expired | downloaded
    pub kind: String,
    /// Who did it: `owner`, `member:<email>`, `worker:<name>`, `signer:<email>`, `amux`.
    pub actor: String,
    #[serde(default)]
    pub signer: String,
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub agent: String,
    #[serde(default)]
    pub detail: Value,
}

/// Who is acting, as the server saw it.
#[derive(Debug, Clone, Default)]
pub struct Who {
    pub actor: String,
    pub ip: String,
    pub agent: String,
}

impl Who {
    pub fn amux() -> Who {
        Who { actor: "amux".into(), ..Who::default() }
    }
}

/// Entries to add in the write that is happening.
#[derive(Default)]
pub struct Log(Vec<Event>);

impl Log {
    pub fn add(&mut self, who: &Who, kind: &str, signer: &str, detail: Value) {
        self.0.push(Event {
            at: now(), kind: kind.into(), actor: who.actor.clone(), signer: signer.into(), ip: who.ip.clone(), agent: who.agent.clone(), detail, seq: 0,
        });
    }
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// One key per use, each derived from the file on disk.
#[derive(Clone)]
pub struct Keys(Arc<[u8; 32]>);

impl Keys {
    pub fn load(home: &Path) -> Result<Keys, String> {
        let p = seal::dir(home).join("mac.key");
        if !p.exists() {
            let mut k = [0u8; 32];
            getrandom::fill(&mut k).map_err(|e| e.to_string())?;
            seal::write_private_new(&p, &k).map_err(|e| format!("{} could not be written: {e}", p.display()))?;
        }
        let k = std::fs::read(&p).map_err(|e| format!("{} could not be read: {e}", p.display()))?;
        let k: [u8; 32] = k.try_into().map_err(|_| format!("{} is damaged: restore it from a backup", p.display()))?;
        Ok(Keys(Arc::new(k)))
    }

    /// HMAC-SHA256 of `parts` under the key for `use_`. Parts are length-prefixed,
    /// so two different lists never read the same.
    pub fn mac(&self, use_: &str, parts: &[&str]) -> Vec<u8> {
        let mut key = [0u8; 32];
        // 32 bytes is always a valid length for HKDF-SHA256.
        if hkdf::Hkdf::<Sha256>::new(None, &self.0[..]).expand(use_.as_bytes(), &mut key).is_err() {
            key = *self.0;
        }
        let mut m = ring::hmac::Context::with_key(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key));
        for p in parts {
            m.update(&(p.len() as u64).to_be_bytes());
            m.update(p.as_bytes());
        }
        m.sign().as_ref().to_vec()
    }
    pub fn tag(&self, use_: &str, parts: &[&str]) -> String {
        hex::encode(self.mac(use_, parts))
    }

    /// What goes in a signer's link: the document, the signer, the link's version
    /// and a checksum over them and the address it was sent to.
    pub fn link(&self, doc: &str, s: &Signer) -> String {
        let tag = self.mac("links", &[doc, &s.id, &s.link.to_string(), &s.email.to_lowercase()]);
        format!("{doc}.{}.{}.{}", s.id, s.link, base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&tag[..20]))
    }
}

/// Compare without telling how much matched.
pub fn same(a: &str, b: &str) -> bool {
    crate::api::auth::constant_time_eq(a.as_bytes(), b.as_bytes())
}

// ---------------------------------------------------------------------------
// Files, named by what is in them
// ---------------------------------------------------------------------------

fn file_path(home: &Path, sha: &str) -> PathBuf {
    seal::dir(home).join("files").join(format!("{sha}.pdf"))
}

pub fn put_file(home: &Path, bytes: &[u8]) -> Res<String> {
    let sha = hex::encode(Sha256::digest(bytes));
    let p = file_path(home, &sha);
    if !p.exists() {
        seal::write_private(&p, bytes).map_err(|e| No::internal(format!("the PDF could not be saved: {e}")))?;
    }
    Ok(sha)
}

/// The file, only if it is still exactly what was stored.
pub fn get_file(home: &Path, sha: &str) -> Res<Vec<u8>> {
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(No::internal("a document names a file that cannot exist"));
    }
    let b = std::fs::read(file_path(home, sha)).map_err(|e| No::internal(format!("the PDF could not be read: {e}")))?;
    if hex::encode(Sha256::digest(&b)) != sha {
        tracing::error!(verdict = "signature_file_changed", measured = true, n_considered = 1, sha, "a stored PDF is not what was stored");
        return Err(No::new(StatusCode::CONFLICT, "file_changed", "The stored PDF is not the one that was saved, so it was not used. Restore it from a backup."));
    }
    Ok(b)
}

// ---------------------------------------------------------------------------
// Reading and writing
// ---------------------------------------------------------------------------

fn broken(what: &str, id: &str) -> No {
    tracing::error!(verdict = "signature_record_changed", measured = true, n_considered = 1, what, id, "a signature record does not match its checksum");
    No::new(StatusCode::CONFLICT, "record_changed", format!("This document's {what} was changed outside amux, so it was not used."))
}

pub fn load(c: &Connection, k: &Keys, id: &str) -> Res<Doc> {
    let row: Option<(String, String)> = c.query_row("SELECT body, mac FROM sig_docs WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let (body, mac) = row.ok_or_else(|| No::new(StatusCode::NOT_FOUND, "not_found", "There is no such document."))?;
    if !same(&mac, &k.tag("docs", &[id, &body])) {
        return Err(broken("record", id));
    }
    serde_json::from_str(&body).map_err(|e| No::internal(format!("document {id} could not be read: {e}")))
}

fn save(c: &Connection, k: &Keys, d: &Doc) -> Res<()> {
    let body = serde_json::to_string(d).map_err(No::internal)?;
    c.execute(
        "INSERT INTO sig_docs (id,status,updated_at,body,mac) VALUES (?1,?2,?3,?4,?5) \
         ON CONFLICT(id) DO UPDATE SET status=?2, updated_at=?3, body=?4, mac=?5",
        params![d.id, d.status.name(), d.updated_at, body, k.tag("docs", &[&d.id, &body])],
    )?;
    Ok(())
}

fn event_mac(k: &Keys, doc: &str, prev: &str, body: &str) -> String {
    k.tag("events", &[doc, prev, body])
}

/// Read, change and store one document in one transaction, with its history.
/// Everything `f` writes through the connection is undone when it refuses.
pub async fn change<T, F>(store: &crate::db::SharedStore, k: &Keys, id: &str, f: F) -> Res<(Doc, T)>
where
    T: Send + 'static,
    F: FnOnce(&Connection, &mut Doc, &mut Log) -> Res<T> + Send + 'static,
{
    let (k, id) = (k.clone(), id.to_string());
    write(store, move |c| {
        let mut d = load(c, &k, &id)?;
        let mut log = Log::default();
        let out = f(c, &mut d, &mut log)?;
        put(c, &k, &mut d, log)?;
        Ok((d, out))
    })
    .await
}

/// Store a document and add to its history.
pub fn put(c: &Connection, k: &Keys, d: &mut Doc, log: Log) -> Res<()> {
    d.updated_at = now();
    for mut e in log.0 {
        d.events += 1;
        e.seq = d.events;
        let body = serde_json::to_string(&e).map_err(No::internal)?;
        let mac = event_mac(k, &d.id, &d.head, &body);
        c.execute("INSERT INTO sig_events (doc_id,seq,body,mac) VALUES (?1,?2,?3,?4)", params![d.id, e.seq, body, mac])?;
        d.head = mac;
    }
    save(c, k, d)
}

/// One write transaction whose refusal comes back as a refusal.
pub async fn write<T, F>(store: &crate::db::SharedStore, f: F) -> Res<T>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> Res<T> + Send + 'static,
{
    let slot: Arc<Mutex<Option<Res<T>>>> = Arc::new(Mutex::new(None));
    let out = slot.clone();
    let done = store
        .write_async(move |c| {
            let r = f(c);
            let ok = r.is_ok();
            *out.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
            // An error rolls the transaction back.
            if ok { Ok(crate::db::WriteOutcome { applied: true, events: vec![] }) } else { Err(rusqlite::Error::ExecuteReturnedResults) }
        })
        .await;
    let got = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    match (got, done) {
        (Some(Err(no)), _) => Err(no),
        (Some(Ok(t)), Ok(_)) => Ok(t),
        (_, Err(e)) => Err(No::internal(format!("this was not saved: {e}"))),
        (None, Ok(_)) => Err(No::internal("this was not saved")),
    }
}

pub async fn read<T, F>(store: &crate::db::SharedStore, f: F) -> Res<T>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> Res<T> + Send + 'static,
{
    store.read_async(move |c| Ok(f(c))).await.map_err(No::internal)?
}

/// Every document, newest first. One that does not check is listed as such, so
/// it is seen rather than missing.
pub fn list(c: &Connection, k: &Keys, limit: usize) -> Res<(Vec<Doc>, Vec<String>)> {
    let mut st = c.prepare("SELECT id FROM sig_docs ORDER BY updated_at DESC LIMIT ?1")?;
    let ids = st.query_map([limit as i64], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let (mut ok, mut bad) = (vec![], vec![]);
    for id in ids {
        match load(c, k, &id) {
            Ok(d) => ok.push(d),
            Err(_) => bad.push(id),
        }
    }
    Ok((ok, bad))
}

/// The history, and whether it is whole: every checksum, every number in order,
/// and as many as the document says.
pub fn history(c: &Connection, k: &Keys, d: &Doc) -> Res<(Vec<Event>, bool)> {
    let mut st = c.prepare("SELECT seq, body, mac FROM sig_events WHERE doc_id=?1 ORDER BY seq")?;
    let rows = st.query_map([&d.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<Vec<(i64, String, String)>>>()?;
    let (mut out, mut prev, mut whole) = (vec![], String::new(), rows.len() as i64 == d.events);
    for (i, (seq, body, mac)) in rows.into_iter().enumerate() {
        whole &= seq == i as i64 + 1 && same(&mac, &event_mac(k, &d.id, &prev, &body));
        prev = mac;
        match serde_json::from_str(&body) {
            Ok(e) => out.push(e),
            Err(_) => whole = false,
        }
    }
    whole &= same(&prev, &d.head);
    if !whole {
        tracing::error!(verdict = "signature_history_changed", measured = true, n_considered = out.len(), id = %d.id, "a document's history does not check");
    }
    Ok((out, whole))
}

/// What a signer filled in, by field id.
pub type Inputs = std::collections::BTreeMap<String, Value>;

pub fn put_inputs(c: &Connection, k: &Keys, doc: &str, signer: &str, v: &Inputs) -> Res<()> {
    let body = json!(v).to_string();
    let mac = k.tag("inputs", &[doc, signer, &body]);
    c.execute("INSERT INTO sig_inputs (doc_id,signer,body,mac) VALUES (?1,?2,?3,?4)", params![doc, signer, body, mac])?;
    Ok(())
}

pub fn inputs(c: &Connection, k: &Keys, doc: &str) -> Res<Inputs> {
    let mut st = c.prepare("SELECT signer, body, mac FROM sig_inputs WHERE doc_id=?1")?;
    let rows = st.query_map([doc], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<Vec<(String, String, String)>>>()?;
    let mut all = Inputs::new();
    for (signer, body, mac) in rows {
        if !same(&mac, &k.tag("inputs", &[doc, &signer, &body])) {
            return Err(broken("signature", doc));
        }
        all.extend(serde_json::from_str::<Inputs>(&body).map_err(No::internal)?);
    }
    Ok(all)
}

// ---------------------------------------------------------------------------
// Templates
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Template {
    pub id: String,
    pub name: String,
    pub created_by: String,
    pub updated_at: i64,
    /// A document with its people taken out.
    pub doc: Doc,
}

pub fn put_template(c: &Connection, k: &Keys, t: &Template) -> Res<()> {
    let body = serde_json::to_string(t).map_err(No::internal)?;
    c.execute("INSERT INTO sig_templates (id,updated_at,body,mac) VALUES (?1,?2,?3,?4)", params![t.id, t.updated_at, body, k.tag("templates", &[&t.id, &body])])?;
    Ok(())
}

pub fn templates(c: &Connection, k: &Keys) -> Res<Vec<Template>> {
    let mut st = c.prepare("SELECT id, body, mac FROM sig_templates ORDER BY updated_at DESC")?;
    let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<Vec<(String, String, String)>>>()?;
    Ok(rows.into_iter().filter(|(id, b, m)| {
        let ok = same(m, &k.tag("templates", &[id, b]));
        if !ok {
            tracing::error!(verdict = "signature_template_changed", measured = true, n_considered = 1, id, "a template does not match its checksum");
        }
        ok
    }).filter_map(|(_, b, _)| serde_json::from_str(&b).ok()).collect())
}
