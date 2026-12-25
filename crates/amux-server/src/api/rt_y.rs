//! Yjs documents for realtime rooms: the merge layer, held by the server with
//! yrs (the Rust port of Yjs). Design: `docs/design/realtime-rooms.md`, "Yjs".
//!
//! Owner, 2026-12-14: keep realtime rooms as the transport (auth, ordering,
//! attribution, the SSE fallback) and add Yjs on top: clients edit Yjs docs
//! and send their updates as room messages; the server applies every update
//! to its own copy of the room's doc, so a late joiner or a reconnecting
//! client syncs from the SERVER, and the server saves the merged result. No
//! Node y-websocket service.
//!
//! Which rooms carry a doc, and where it is kept:
//! - `doc:<name>`: a document with no file behind it (an app's shared notes).
//!   Saved as the encoded Yjs state under `<AMUX_HOME>/rt/docs/`, loaded on
//!   first use, so a deploy loses nothing.
//! - `file:<path>.md`: a shared markdown file. The doc's text `content` IS the
//!   file: the server fills it from disk on first use and writes the merged
//!   text back (debounced). A change made on disk by anything else (a worker,
//!   an editor) is read back into the doc and reaches every client.
//! - `worker:<name>`: the message being written to that worker, in the text
//!   `draft`. Saved as plain text under `<AMUX_HOME>/rt/drafts/` (readable by the
//!   owner's account only) and rebuilt from it each time the room opens.
//! - any other room gets a doc the first time someone sends a Yjs update in
//!   it, held in memory only.
//!
//! Offsets are UTF-16, as in the browser's Yjs, so a text index means the same
//! thing on both sides.

use base64::Engine as _;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use yrs::updates::decoder::Decode;
use yrs::types::Delta;
use yrs::{Any, Doc, GetString, Observable, OffsetKind, Options, Out, ReadTxn, StateVector, Text, Transact, Update};

use super::doc_api::Who;
use super::doc_edits::Tracker;

/// The shared text of a markdown file room.
pub(crate) const MD_TEXT: &str = "content";
/// The unsent message in a worker's room.
pub(crate) const DRAFT_TEXT: &str = "draft";
/// How long a doc waits after its last change before it is saved.
pub(crate) const SAVE_DEBOUNCE_MS: u128 = 700;
/// The largest markdown file a room will mirror (bigger stays a plain file).
pub(crate) const MAX_MD_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Backing {
    /// `doc:<name>`, saved at this path.
    Doc(PathBuf),
    /// `file:<path>.md`: the doc's text is the file.
    Markdown(PathBuf),
    /// `worker:<name>`: the unsent message, as text.
    Draft(PathBuf),
    Memory,
}

pub(crate) struct YRoom {
    pub doc: Doc,
    pub backing: Backing,
    /// Changed since the last save, and when.
    pub dirty: Option<Instant>,
    /// The file's mtime when the server last read or wrote it (markdown).
    pub disk_mtime: Option<SystemTime>,
    /// The text last written to or read from disk (markdown).
    pub disk_text: String,
    /// The doc as it was when it last matched the disk (markdown). A change
    /// made on disk is applied to this copy and merged into the room like any
    /// other editor's, so nothing typed in the meantime can be dropped.
    base: Option<Doc>,
    /// The disk text members were last told is saved.
    told_saved: Option<String>,
    /// The file went missing: since when, and whether members were told.
    gone: Option<(Instant, bool)>,
    /// Who changed the doc since its last save, so the saved version names
    /// them instead of a fixed "editor" (A13).
    editors: Vec<String>,
    /// The next save pass writes this doc without waiting out the debounce:
    /// an API caller reads the file as soon as it is answered.
    save_soon: bool,
    /// The text of `base`: what the file was last agreed to hold (markdown).
    agreed: String,
    /// How to walk back from `agreed` through what the file held before it,
    /// newest last, so a whole file written from an older read is recognised.
    past: VecDeque<Step>,
    /// Nobody has the file open; the doc is kept for `past` alone.
    pub kept: bool,
    /// Who wrote which part, and the edits being made (markdown).
    tracker: Option<Tracker>,
    /// What the shared text's observer saw change, one list per transaction.
    seen: Arc<Mutex<Vec<Vec<super::doc_merge::Change>>>>,
}

/// A text event as changes against the text before it.
fn changes_of(delta: &[Delta]) -> Vec<super::doc_merge::Change> {
    let mut out: Vec<super::doc_merge::Change> = Vec::new();
    let mut at = 0;
    for d in delta {
        match d {
            Delta::Retain(n, _) => at += n,
            Delta::Deleted(n) => {
                out.push((at, *n, String::new()));
                at += n;
            }
            Delta::Inserted(v, _) => {
                // Anything but text takes one place in it.
                let s = match v {
                    Out::Any(Any::String(s)) => s.to_string(),
                    _ => "\u{fffc}".to_string(),
                };
                match out.last_mut() {
                    Some((o, n, ins)) if *o + *n == at => ins.push_str(&s),
                    _ => out.push((at, 0, s)),
                }
            }
        }
    }
    out
}

/// One change of the file's text, backwards.
struct Step {
    at: Instant,
    back: Vec<super::doc_merge::Change>,
    /// Made in the document (typed, or through the edit call), not on disk.
    live: bool,
}

/// Steps kept per file; a file saved every 700 ms fills this in 45 minutes.
const PAST_STEPS: usize = 4096;
/// Text compared per disk write before older steps are left out.
const PAST_COMPARE_BYTES: usize = 256 * 1024 * 1024;
/// Past texts measured exactly per disk write.
const PAST_MEASURED: usize = 512;
/// Docs kept after their last page left: how many, and how much text.
const KEPT_MAX: usize = 200;
const KEPT_MAX_BYTES: usize = 64 * 1024 * 1024;

/// How long text typed in a document is protected from a whole file written
/// from before it (`AMUX_DOC_STALE_GUARD_MINS`, default 30; 0 turns it off).
fn stale_guard() -> Duration {
    let mins = std::env::var("AMUX_DOC_STALE_GUARD_MINS").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(30);
    Duration::from_secs(mins.saturating_mul(60))
}

/// Whole-file writes found to be from an older read and merged, since start.
pub(crate) static STALE_MERGED: AtomicU64 = AtomicU64::new(0);

/// What is known about a write to a file before the room sees it on disk.
enum Hint {
    /// These exact bytes were written through amux by `who`. `current` when
    /// they had the newest text: a save that named its version, a restore, an
    /// upload over the file.
    Wrote { who: Who, current: bool },
    /// This worker's hook says it just wrote the file.
    By(Who),
    /// A file tool is about to edit the file as it holds these bytes.
    ReadAt,
}

/// (file, sha256 of the text, when, what), newest last.
type Hints = VecDeque<(PathBuf, String, Instant, Hint)>;

fn hints() -> &'static Mutex<Hints> {
    static H: OnceLock<Mutex<Hints>> = OnceLock::new();
    H.get_or_init(Default::default)
}

fn hint(path: &Path, sha: String, h: Hint) {
    let mut q = hints().lock().unwrap_or_else(|p| p.into_inner());
    q.retain(|(_, _, at, _)| at.elapsed() < Duration::from_secs(120));
    if q.len() >= 1024 {
        q.pop_front();
    }
    q.push_back((super::fs::resolve_nonstrict(path), sha, Instant::now(), h));
}

/// `who` is about to write `bytes` to `path`. `current`: they had its newest
/// text, so what they leave out they meant to.
pub(crate) fn expect_write(path: &Path, bytes: &[u8], who: &Who, current: bool) {
    hint(path, super::ledger::sha256_hex(bytes), Hint::Wrote { who: who.clone(), current });
}

/// `who` just wrote `path`, and the room has not seen the change yet.
pub(crate) fn expect_name(path: &Path, who: Who) {
    hint(path, String::new(), Hint::By(who));
}

/// Who made the change found on disk, when anything said.
fn who_wrote(path: &Path, now: &str) -> Who {
    let (path, sha) = (super::fs::resolve_nonstrict(path), super::ledger::sha256_hex(now.as_bytes()));
    let q = hints().lock().unwrap_or_else(|p| p.into_inner());
    let mut named = None;
    for (_, h, at, what) in q.iter().rev().filter(|x| x.0 == path) {
        match what {
            Hint::Wrote { who, .. } if *h == sha => return who.clone(),
            Hint::By(who) if at.elapsed() < Duration::from_secs(5) => named = named.or_else(|| Some(who.clone())),
            _ => {}
        }
    }
    named.unwrap_or_else(Who::unknown_on_disk)
}

/// A file tool that edits in place is about to run on `path`, which holds the
/// text with this hash (`native_status` pre-images).
pub(crate) fn expect_tool_edit(path: &Path, sha: &str) {
    hint(path, sha.to_string(), Hint::ReadAt);
}

/// Bytes `a` and `b` do not share, compared line by line, whatever the order.
fn unshared(a: &HashMap<&str, usize>, a_len: usize, b: &str) -> usize {
    let mut used: HashMap<&str, usize> = HashMap::new();
    let mut common = 0;
    for l in b.split_inclusive('\n') {
        let n = used.entry(l).or_default();
        *n += 1;
        if a.get(l).is_some_and(|have| *have >= *n) {
            common += l.len();
        }
    }
    a_len + b.len() - 2 * common
}

/// How much has to be deleted and inserted to make `b` of `a`.
fn change_size(a: &str, b: &str) -> u32 {
    line_edits(a, b).iter().map(|(_, del, ins)| del + super::doc_merge::units(ins)).sum()
}

/// Whether whoever wrote `now` had read past `text`: it holds a line, or part
/// of one, that was added between `text` and `newest`.
fn read_past(text: &str, newest: &str, now: &str) -> bool {
    line_edits(text, newest).iter().flat_map(|(_, _, ins)| ins.lines()).map(str::trim).any(|l| l.len() >= 8 && now.contains(l) && !text.contains(l))
}

/// A file replaced by unlink and create is missing for a moment; only one
/// still missing after this is called deleted.
const GONE_AFTER_MS: u128 = 1500;

fn new_doc() -> Doc {
    Doc::with_options(Options { offset_kind: OffsetKind::Utf16, ..Options::default() })
}

pub(crate) fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}
pub(crate) fn unb64(s: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::STANDARD.decode(s).map_err(|e| format!("not base64: {e}"))
}

/// The folder `doc:` rooms are saved in.
pub(crate) fn docs_dir(home: &Path) -> PathBuf {
    home.join("rt").join("docs")
}

/// A `doc:` room name is a short slug path: letters, digits, `.`, `_`, `-`
/// and `:` (a namespace separator), so it maps to one file and no other.
pub(crate) fn valid_doc_name(name: &str) -> bool {
    (1..=200).contains(&name.len())
        && !name.starts_with(['.', ':'])
        && !name.contains("..")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'))
}

pub(crate) fn doc_path(home: &Path, name: &str) -> PathBuf {
    docs_dir(home).join(format!("{}.yjs", name.replace(':', "~")))
}

/// Does this room keep a doc from the moment someone joins it?
pub(crate) fn backing_for(home: &Path, room: &str) -> Option<Backing> {
    if let Some(name) = room.strip_prefix("doc:") {
        return Some(Backing::Doc(doc_path(home, name)));
    }
    if let Some(name) = room.strip_prefix("worker:").filter(|n| valid_doc_name(n)) {
        // Only for a worker there is: a deleted one leaves no draft behind, and a page
        // showing a name this server does not know keeps its own copy, as before.
        let worker = name.split(':').next().unwrap_or(name);
        return home.join("sessions").join(format!("{worker}.env")).is_file().then(|| Backing::Draft(draft_path(home, name)));
    }
    let path = room.strip_prefix("file:")?;
    let lower = path.to_ascii_lowercase();
    (lower.ends_with(".md") || lower.ends_with(".markdown")).then(|| Backing::Markdown(PathBuf::from(path)))
}

/// Whether a markdown file can be a room's doc: small enough and text, or not
/// there yet. One that cannot is not opened as an empty doc: its page showed
/// nothing, and the first key typed replaced the file (2026-12-23).
pub(crate) fn can_open(b: &Backing) -> bool {
    let Backing::Markdown(p) = b else { return true };
    match std::fs::metadata(p) {
        Ok(m) => m.len() <= MAX_MD_BYTES && std::fs::read_to_string(p).is_ok(),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

impl YRoom {
    /// Open a room's doc from its backing: the saved state, the file's text,
    /// or nothing.
    pub(crate) fn open(backing: Backing) -> Self {
        let doc = new_doc();
        let mut room = YRoom { doc, backing, dirty: None, disk_mtime: None, disk_text: String::new(), base: None, told_saved: None, gone: None, editors: Vec::new(), save_soon: false, agreed: String::new(), past: VecDeque::new(), kept: false, tracker: None, seen: Default::default() };
        match room.backing.clone() {
            Backing::Doc(path) => {
                if let Ok(bytes) = std::fs::read(&path) {
                    match Update::decode_v1(&bytes) {
                        Ok(u) => {
                            if let Err(e) = room.doc.transact_mut().apply_update(u) {
                                tracing::warn!(path = %path.display(), error = %e, verdict = "rt_y_load_failed", "a saved Yjs doc could not be applied; starting empty and keeping the file");
                            }
                        }
                        Err(e) => tracing::warn!(path = %path.display(), error = %e, verdict = "rt_y_load_failed", "a saved Yjs doc could not be decoded; starting empty and keeping the file"),
                    }
                }
            }
            Backing::Markdown(path) => {
                let small = std::fs::metadata(&path).map(|m| m.len() <= MAX_MD_BYTES).unwrap_or(true);
                let text = if small { std::fs::read_to_string(&path).unwrap_or_default() } else { String::new() };
                if !text.is_empty() {
                    let t = room.doc.get_or_insert_text(MD_TEXT);
                    let mut txn = room.doc.transact_mut();
                    t.insert(&mut txn, 0, &text);
                }
                if super::doc_edits::enabled() {
                    let seen = room.seen.clone();
                    room.doc.get_or_insert_text(MD_TEXT).observe("amux-doc-edits", move |txn, e| {
                        seen.lock().unwrap_or_else(|p| p.into_inner()).push(changes_of(e.delta(txn)));
                    });
                    room.tracker = Some(Tracker::new(&path, &text));
                }
                room.agreed = text.clone();
                room.disk_text = text;
                room.disk_mtime = mtime(&path);
                room.base = Some(new_doc());
                room.sync_base();
            }
            Backing::Draft(path) => match std::fs::read_to_string(&path) {
                Ok(text) => room.doc.get_or_insert_text(DRAFT_TEXT).insert(&mut room.doc.transact_mut(), 0, &text),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!(path = %path.display(), error = %e, verdict = "rt_y_load_failed", "a saved draft could not be read; starting empty"),
            },
            Backing::Memory => {}
        }
        room
    }

    /// Apply a client's update. The returned bytes are what to relay.
    pub(crate) fn apply(&mut self, bytes: &[u8]) -> Result<(), String> {
        let u = Update::decode_v1(bytes).map_err(|e| format!("not a Yjs update: {e}"))?;
        self.doc.transact_mut().apply_update(u).map_err(|e| format!("Yjs update could not be applied: {e}"))?;
        self.dirty = Some(Instant::now());
        Ok(())
    }

    /// Apply a member's update and remember who made it, for the saved version.
    pub(crate) fn apply_from(&mut self, bytes: &[u8], actor: &str, who: &Who) -> Result<(), String> {
        self.apply(bytes)?;
        self.changed_by(actor);
        self.track(who);
        Ok(())
    }

    /// Who this save is by: the members who changed it since the last one.
    fn take_editors(&mut self) -> String {
        let who = std::mem::take(&mut self.editors);
        if who.is_empty() { "editor".to_string() } else { who.join(",") }
    }

    /// The disk now holds this doc's text: bring the disk copy to it.
    fn sync_base(&mut self) {
        let Some(base) = &self.base else { return };
        let have = base.transact().state_vector();
        let missing = self.doc.transact().encode_state_as_update_v1(&have);
        let applied = Update::decode_v1(&missing).map_err(|e| e.to_string())
            .and_then(|u| base.transact_mut().apply_update(u).map_err(|e| e.to_string()));
        if let Err(e) = applied {
            tracing::warn!(error = %e, verdict = "rt_y_base_sync_failed", "the disk copy of a shared file could not be brought up to date");
        }
    }

    /// What the disk holds, for a page: its text's fingerprint and etag. A page
    /// that drops off goes back to ordinary saves from exactly this version.
    pub(crate) fn disk_state(&self) -> Option<serde_json::Value> {
        let Backing::Markdown(path) = &self.backing else { return None };
        Some(serde_json::json!({"h": text_hash(&self.disk_text), "etag": super::file_viewer::current_etag(path)}))
    }

    /// The same, when it changed since the members were last told.
    pub(crate) fn newly_saved(&mut self) -> Option<serde_json::Value> {
        if self.told_saved.as_deref() == Some(self.disk_text.as_str()) {
            return None;
        }
        self.told_saved = Some(self.disk_text.clone());
        self.disk_state()
    }

    /// The file went from `agreed` to `next`.
    fn stepped(&mut self, next: &str, live: bool) {
        let back = line_edits(next, &self.agreed);
        if back.is_empty() {
            return;
        }
        self.past.push_back(Step { at: Instant::now(), back, live });
        self.agreed = next.to_string();
        let keep = stale_guard();
        while self.past.len() > PAST_STEPS || self.past.front().is_some_and(|s| s.at.elapsed() >= keep) {
            self.past.pop_front();
        }
    }

    /// Text typed here recently enough that a stale write could still delete it.
    fn guarding(&self) -> bool {
        let keep = stale_guard();
        self.past.iter().any(|s| s.live && s.at.elapsed() < keep)
    }

    /// The file on disk now reads `now`. When that was written from an older
    /// read, the text it should read instead: only what the writer changed,
    /// with everything typed here since kept.
    ///
    /// The older read is the past text `now` is the smallest change from, unless
    /// the newest text is as close, by whole lines or by characters. A past text
    /// is ruled out when `now` holds something added after it: the writer had
    /// read that. Only texts from before something typed here count, so a
    /// worker can still undo its own writes. A writer that read
    /// the newest text and meant to delete a person's line looks the same as
    /// one that never saw it; the line stays, which is the safe mistake, and
    /// the edit call (`doc_api.rs`) can delete it.
    fn without_stale_deletes(&self, now: &str) -> Option<String> {
        if !self.past.iter().any(|s| s.live) || stale_guard().is_zero() {
            return None;
        }
        let Backing::Markdown(path) = &self.backing else { return None };
        let path = super::fs::resolve_nonstrict(path);
        let (mut current, mut read_at) = (false, None);
        {
            let sha = super::ledger::sha256_hex(now.as_bytes());
            let q = hints().lock().unwrap_or_else(|p| p.into_inner());
            for (_, h, at, what) in q.iter().filter(|x| x.0 == path) {
                match what {
                    Hint::Wrote { current: c, .. } => current |= *c && *h == sha,
                    Hint::ReadAt if at.elapsed() < Duration::from_secs(120) => read_at = Some(h.clone()),
                    Hint::ReadAt | Hint::By(_) => {}
                }
            }
        }
        let is_read = |t: &str| read_at.as_ref().is_some_and(|h| *h == super::ledger::sha256_hex(t.as_bytes()));
        if current || is_read(&self.agreed) {
            return None;
        }
        let mut lines: HashMap<&str, usize> = HashMap::new();
        for l in now.split_inclusive('\n') {
            *lines.entry(l).or_default() += 1;
        }
        let newest = unshared(&lines, now.len(), &self.agreed);
        let mut best = (change_size(&self.agreed, now), None);
        let (mut text, mut unseen_typing, mut compared, mut measured) = (self.agreed.clone(), false, 0, 0);
        let keep = stale_guard();
        for s in self.past.iter().rev() {
            if s.at.elapsed() >= keep || compared > PAST_COMPARE_BYTES || measured >= PAST_MEASURED {
                break;
            }
            text = super::doc_merge::apply(&text, &s.back);
            compared += text.len();
            unseen_typing |= s.live;
            if is_read(&text) {
                best = (0, unseen_typing.then(|| text.clone()));
                break;
            }
            // Lines first: cheap, and it leaves few texts to measure exactly.
            let coarse = unshared(&lines, now.len(), &text);
            if coarse >= newest {
                continue;
            }
            measured += 1;
            let d = change_size(&text, now);
            if d < best.0 && !read_past(&text, &self.agreed, now) {
                best = (d, unseen_typing.then(|| text.clone()));
            }
        }
        let read = best.1?;
        let merged = super::doc_merge::merge3(&read, &self.agreed, now);
        (merged != now).then_some(merged)
    }

    /// The file now reads `now` on disk. Returns the update that merges the
    /// change into the room, already applied here, for relaying.
    fn merge_disk(&mut self, now: &str, who: &Who) -> Result<Option<Vec<u8>>, String> {
        let Some(base) = &self.base else { return Ok(None) };
        let t = base.get_or_insert_text(MD_TEXT);
        let before = base.transact().state_vector();
        let old = t.get_string(&base.transact());
        {
            let mut txn = base.transact_mut();
            // Last first, so the earlier offsets stay true.
            for (at, del, ins) in line_edits(&old, now).into_iter().rev() {
                if del > 0 {
                    t.remove_range(&mut txn, at, del);
                }
                if !ins.is_empty() {
                    t.insert(&mut txn, at, &ins);
                }
            }
        }
        let upd = base.transact().encode_state_as_update_v1(&before);
        self.apply(&upd)?;
        self.track(who);
        Ok(Some(upd))
    }

    pub(crate) fn is_markdown(&self) -> bool {
        matches!(self.backing, Backing::Markdown(_))
    }

    /// An edit the server made is not in the file yet.
    pub(crate) fn unsaved(&self) -> bool {
        self.save_soon && self.dirty.is_some()
    }

    /// Make the server's own edits to the shared text for `who` (`changes` in
    /// order, against the text as it is now). Returns the update to relay.
    pub(crate) fn edit(&mut self, changes: &[super::doc_merge::Change], who: &Who) -> Vec<u8> {
        let t = self.doc.get_or_insert_text(MD_TEXT);
        let before = self.doc.transact().state_vector();
        {
            let mut txn = self.doc.transact_mut();
            // Last first, so the earlier offsets stay true.
            for (at, del, ins) in changes.iter().rev() {
                if *del > 0 {
                    t.remove_range(&mut txn, *at, *del);
                }
                if !ins.is_empty() {
                    t.insert(&mut txn, *at, ins);
                }
            }
        }
        self.changed_by(&who.name);
        self.track(who);
        self.save_soon = true;
        self.doc.transact().encode_state_as_update_v1(&before)
    }

    /// What just changed was made by `who`.
    fn track(&mut self, who: &Who) {
        let Some(t) = &mut self.tracker else { return };
        let now = Instant::now();
        for changes in std::mem::take(&mut *self.seen.lock().unwrap_or_else(|p| p.into_inner())) {
            t.change(&changes, who, now);
        }
        let have = self.doc.get_or_insert_text(MD_TEXT).len(&self.doc.transact()) as usize;
        if t.len() != have {
            tracing::warn!(tracked = t.len(), have, actor = %who.actor, verdict = "doc_edits_out_of_step", measured = true, n_considered = 1,
                "the edit record lost its place in a document; who wrote its text so far is unknown");
            let text = self.text(MD_TEXT);
            if let Backing::Markdown(path) = &self.backing {
                self.tracker = Some(Tracker::new(path, &text));
            }
        }
    }

    /// Edits whose burst has ended, for the recorder.
    pub(crate) fn settled_edits(&mut self, now: Instant, all: bool) -> Option<super::doc_edits::Job> {
        self.tracker.as_mut()?.settled(now, all)
    }

    pub(crate) fn pending_edits(&self) -> usize {
        self.tracker.as_ref().map_or(0, Tracker::pending)
    }

    /// A worker's hook says it wrote this file. True when that named a change
    /// already found on disk.
    pub(crate) fn name_disk_change(&mut self, who: &Who) -> bool {
        self.tracker.as_mut().is_some_and(|t| t.name_disk_change(who, Instant::now()))
    }

    fn changed_by(&mut self, actor: &str) {
        self.dirty = Some(Instant::now());
        if !actor.is_empty() && !self.editors.iter().any(|e| e == actor) {
            self.editors.push(actor.to_string());
        }
    }

    /// The whole doc as one update, or what a client holding `sv` is missing.
    pub(crate) fn state(&self, sv: Option<&[u8]>) -> Vec<u8> {
        let sv = sv.and_then(|b| StateVector::decode_v1(b).ok()).unwrap_or_default();
        self.doc.transact().encode_state_as_update_v1(&sv)
    }

    pub(crate) fn state_vector(&self) -> Vec<u8> {
        use yrs::updates::encoder::Encode;
        self.doc.transact().state_vector().encode_v1()
    }

    pub(crate) fn text(&self, name: &str) -> String {
        let t = self.doc.get_or_insert_text(name);
        let txn = self.doc.transact();
        t.get_string(&txn)
    }
}

/// What a save pass did to one room.
#[derive(Debug, PartialEq)]
pub(crate) enum Saved {
    Nothing,
    Wrote,
    /// The file changed on disk; this update brings the doc to it.
    ReadBack(Vec<u8>),
    /// The file was deleted or moved while open. Said once.
    Gone,
    Failed(String),
}

/// Save a room if its debounce has passed, and for a markdown file pick up a
/// change made on disk by something else.
pub(crate) fn save_room(r: &mut YRoom, now: Instant, force: bool) -> Saved {
    let due = r.dirty.is_some_and(|t| force || r.save_soon || now.duration_since(t).as_millis() >= SAVE_DEBOUNCE_MS);
    match r.backing.clone() {
        Backing::Memory => Saved::Nothing,
        Backing::Draft(path) => {
            if !due {
                return Saved::Nothing;
            }
            match save_draft(&path, &r.text(DRAFT_TEXT)) {
                Ok(()) => {
                    r.dirty = None;
                    Saved::Wrote
                }
                Err(e) => Saved::Failed(e),
            }
        }
        Backing::Doc(path) => {
            if !due {
                return Saved::Nothing;
            }
            let bytes = r.state(None);
            match write_atomic(&path, &bytes) {
                Ok(()) => {
                    r.dirty = None;
                    Saved::Wrote
                }
                Err(e) => Saved::Failed(e),
            }
        }
        Backing::Markdown(path) => {
            let on_disk = mtime(&path);
            if on_disk.is_none() && r.disk_mtime.is_some() && !force {
                // Not written back: that would undo someone's delete. What was
                // typed and not yet saved is kept in the room, and written when
                // it closes.
                let (since, told) = *r.gone.get_or_insert((now, false));
                if told || now.duration_since(since).as_millis() < GONE_AFTER_MS {
                    return Saved::Nothing;
                }
                r.gone = Some((since, true));
                return Saved::Gone;
            }
            r.gone = None;
            if on_disk.is_some() && on_disk != r.disk_mtime {
                let now_text = match std::fs::read_to_string(&path) {
                    Ok(t) => t,
                    // Never read as an empty file: that would erase the doc.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Saved::Nothing,
                    Err(e) => return Saved::Failed(format!("the file changed on disk and could not be read: {e}")),
                };
                if now_text != r.disk_text {
                    let kept = r.without_stale_deletes(&now_text);
                    let merged = r.merge_disk(kept.as_deref().unwrap_or(&now_text), &who_wrote(&path, &now_text));
                    r.stepped(&now_text, false);
                    if let Some(k) = kept {
                        STALE_MERGED.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!(path = %path.display(), kept_bytes = k.len().saturating_sub(now_text.len()), verdict = "rt_y_stale_write_merged",
                            measured = true, n_considered = r.past.len(),
                            "a whole file was written from an older read; what was typed since was kept and only the writer's own changes were taken");
                        r.stepped(&k, true);
                    }
                    r.disk_mtime = on_disk;
                    r.disk_text = now_text;
                    return match merged {
                        Ok(upd) => {
                            if r.text(MD_TEXT) == r.disk_text {
                                r.dirty = None;
                            }
                            // Closing: there is no later pass to write the merge.
                            if force && r.dirty.is_some() {
                                return save_room(r, now, true);
                            }
                            upd.map(Saved::ReadBack).unwrap_or(Saved::Nothing)
                        }
                        Err(e) => Saved::Failed(e),
                    };
                }
                r.disk_mtime = on_disk;
            }
            if !due {
                return Saved::Nothing;
            }
            let text = r.text(MD_TEXT);
            if text == r.disk_text {
                r.dirty = None;
                return Saved::Nothing;
            }
            // Keep the bytes this save replaces, then the saved text, one
            // version per editing session (docs/design/universal-versioning.md).
            super::versions::record_pre_image(&path);
            match write_atomic(&path, text.as_bytes()) {
                Ok(()) => {
                    let who = r.take_editors();
                    super::versions::record_file_coalesced(&path, &who, "editor", 300.0);
                    r.stepped(&text, true);
                    r.disk_text = text;
                    r.disk_mtime = mtime(&path);
                    r.dirty = None;
                    r.save_soon = false;
                    r.sync_base();
                    Saved::Wrote
                }
                Err(e) => Saved::Failed(e),
            }
        }
    }
}

/// FNV-1a over UTF-16 units, which is what the page's own copy computes
/// (`_mdxTextHash` in app.js).
pub(crate) fn text_hash(s: &str) -> u32 {
    s.encode_utf16().fold(0x811c_9dc5_u32, |h, u| (h ^ u as u32).wrapping_mul(0x0100_0193))
}

/// The edits that turn `old` into `new`, as (offset, deleted length, inserted
/// text) in UTF-16 units of `old`, in order. Found line by line, so two changes
/// far apart are two small edits and the lines between them are not touched.
pub(crate) fn line_edits(old: &str, new: &str) -> Vec<(u32, u32, String)> {
    let (o, n): (Vec<&str>, Vec<&str>) = (old.split_inclusive('\n').collect(), new.split_inclusive('\n').collect());
    let mut pre = 0;
    while pre < o.len() && pre < n.len() && o[pre] == n[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < o.len() - pre && suf < n.len() - pre && o[o.len() - 1 - suf] == n[n.len() - 1 - suf] {
        suf += 1;
    }
    let (mo, mn) = (&o[pre..o.len() - suf], &n[pre..n.len() - suf]);
    // Runs of changed lines: (old range, new range) within the middle.
    let mut runs: Vec<(usize, usize, usize, usize)> = Vec::new();
    if mo.len().saturating_mul(mn.len()) > 4_000_000 {
        // Too different to compare line by line; one edit is still right.
        runs.push((0, mo.len(), 0, mn.len()));
    } else {
        let w = mn.len() + 1;
        let mut lcs = vec![0u32; (mo.len() + 1) * w];
        for i in (0..mo.len()).rev() {
            for j in (0..mn.len()).rev() {
                lcs[i * w + j] = if mo[i] == mn[j] { lcs[(i + 1) * w + j + 1] + 1 } else { lcs[(i + 1) * w + j].max(lcs[i * w + j + 1]) };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < mo.len() || j < mn.len() {
            let (i0, j0) = (i, j);
            while (i < mo.len() || j < mn.len()) && !(i < mo.len() && j < mn.len() && mo[i] == mn[j]) {
                if j >= mn.len() || (i < mo.len() && lcs[(i + 1) * w + j] >= lcs[i * w + j + 1]) {
                    i += 1;
                } else {
                    j += 1;
                }
            }
            if (i, j) != (i0, j0) {
                runs.push((i0, i, j0, j));
            }
            while i < mo.len() && j < mn.len() && mo[i] == mn[j] {
                i += 1;
                j += 1;
            }
        }
    }
    let units = |s: &str| s.encode_utf16().count() as u32;
    let mut out = Vec::new();
    let mut at: u32 = o[..pre].iter().map(|l| units(l)).sum();
    let mut seen = 0;
    for (i0, i1, j0, j1) in runs {
        at += mo[seen..i0].iter().map(|l| units(l)).sum::<u32>();
        seen = i1;
        // Within a changed run, keep the characters both sides share at its ends.
        let (a, b): (Vec<char>, Vec<char>) = (mo[i0..i1].concat().chars().collect(), mn[j0..j1].concat().chars().collect());
        let mut p = 0;
        while p < a.len() && p < b.len() && a[p] == b[p] {
            p += 1;
        }
        let mut q = 0;
        while q < a.len() - p && q < b.len() - p && a[a.len() - 1 - q] == b[b.len() - 1 - q] {
            q += 1;
        }
        let len = |c: &[char]| c.iter().map(|c| c.len_utf16() as u32).sum::<u32>();
        out.push((at + len(&a[..p]), len(&a[p..a.len() - q]), b[p..b.len() - q].iter().collect()));
        at += len(&a);
    }
    out
}

/// Where the unsent message to a worker is kept.
pub(crate) fn draft_path(home: &Path, worker: &str) -> PathBuf {
    home.join("rt").join("drafts").join(format!("{}.txt", worker.replace(':', "~")))
}

/// An unsent message can hold anything, so its folder is private. A sent or
/// cleared one leaves no file.
fn save_draft(path: &Path, text: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    if text.is_empty() {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        };
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    }
    write_atomic(path, text.as_bytes())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension(format!("{}.rt-tmp", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| {
        if let Err(rm) = std::fs::remove_file(&tmp) {
            tracing::warn!(tmp = %tmp.display(), error = %rm, verdict = "rt_y_tmp_left", "a failed save left its temp file behind");
        }
        e.to_string()
    })
}

/// Keep a closed document's doc a while when text was typed in it recently: a
/// worker may still write the whole file from what it read before that.
pub(crate) fn keep_closed(rooms: &mut HashMap<String, YRoom>, room: &str, mut d: YRoom) -> bool {
    if !d.is_markdown() || !d.guarding() || d.dirty.is_some() || d.disk_mtime.is_none() {
        return false;
    }
    let (n, bytes) = rooms.values().filter(|x| x.kept).fold((0, d.agreed.len()), |(n, b), x| (n + 1, b + x.agreed.len()));
    if n >= KEPT_MAX || bytes > KEPT_MAX_BYTES {
        tracing::warn!(room, kept = n, bytes, verdict = "rt_y_not_kept", measured = true, n_considered = n,
            "too many recently edited documents are kept; a stale write to this one will not be recognised");
        return false;
    }
    d.kept = true;
    d.told_saved = Some(d.disk_text.clone());
    rooms.insert(room.to_string(), d);
    true
}

/// Let go of kept docs whose typing is old enough, or whose file is gone.
pub(crate) fn drop_kept(rooms: &mut HashMap<String, YRoom>) {
    rooms.retain(|_, d| !d.kept || (d.dirty.is_some() || d.guarding()) && !matches!(d.gone, Some((_, true))));
}

/// Every room's doc, by room key. A separate lock from the hub's, taken
/// inside it (the hub lock first, always), so applying an update is ordered
/// with the relay of the same message.
#[derive(Default)]
pub(crate) struct Docs {
    pub rooms: Mutex<HashMap<String, YRoom>>,
}

pub(crate) fn docs() -> &'static Docs {
    static D: OnceLock<Docs> = OnceLock::new();
    D.get_or_init(Docs::default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use yrs::Text;

    fn who(actor: &str) -> Who {
        Who { actor: actor.into(), name: actor.into(), via: "room", ..Who::unknown_on_disk() }
    }
    fn client() -> Doc {
        new_doc()
    }
    fn edit(d: &Doc, at: u32, s: &str) -> Vec<u8> {
        let t = d.get_or_insert_text(MD_TEXT);
        let before = d.transact().state_vector();
        {
            let mut txn = d.transact_mut();
            t.insert(&mut txn, at, s);
        }
        d.transact().encode_state_as_update_v1(&before)
    }
    fn apply(d: &Doc, u: &[u8]) {
        d.transact_mut().apply_update(Update::decode_v1(u).unwrap()).unwrap();
    }
    fn text(d: &Doc) -> String {
        let t = d.get_or_insert_text(MD_TEXT);
        t.get_string(&d.transact())
    }

    #[test]
    fn concurrent_edits_from_two_clients_converge_through_the_server() {
        let mut server = YRoom::open(Backing::Memory);
        let (a, b) = (client(), client());
        let base = edit(&a, 0, "hello world");
        server.apply(&base).unwrap();
        apply(&b, &server.state(None));
        // Both edit at the same moment, neither has seen the other.
        let ua = edit(&a, 5, ", dear");
        let ub = edit(&b, 11, "!");
        server.apply(&ua).unwrap();
        server.apply(&ub).unwrap();
        apply(&a, &ub);
        apply(&b, &ua);
        assert_eq!(text(&a), "hello, dear world!");
        assert_eq!(text(&a), text(&b));
        assert_eq!(server.text(MD_TEXT), text(&a), "the server's copy is the merged doc");
    }

    #[test]
    fn a_reconnect_sends_only_what_each_side_is_missing() {
        let mut server = YRoom::open(Backing::Memory);
        let a = client();
        server.apply(&edit(&a, 0, "shared")).unwrap();
        // b was offline: it edits its own copy, then reconnects.
        let b = client();
        apply(&b, &server.state(None));
        let offline = edit(&b, 6, " offline");
        let _ = offline;
        server.apply(&edit(&a, 0, "> ")).unwrap();
        // b asks with its state vector, gets what it lacks...
        use yrs::updates::encoder::Encode;
        let b_sv = b.transact().state_vector().encode_v1();
        apply(&b, &server.state(Some(&b_sv)));
        // ...and sends what the server lacks, by the server's state vector.
        let srv_sv = StateVector::decode_v1(&server.state_vector()).unwrap();
        server.apply(&b.transact().encode_state_as_update_v1(&srv_sv)).unwrap();
        assert_eq!(text(&b), "> shared offline");
        assert_eq!(server.text(MD_TEXT), text(&b));
        // A replayed update is harmless.
        let again = b.transact().encode_state_as_update_v1(&StateVector::default());
        server.apply(&again).unwrap();
        assert_eq!(server.text(MD_TEXT), "> shared offline");
    }

    #[test]
    fn a_doc_room_is_saved_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = doc_path(dir.path(), "app:pricing:notes");
        assert!(path.ends_with("app~pricing~notes.yjs"));
        let mut r = YRoom::open(Backing::Doc(path.clone()));
        r.apply(&edit(&client(), 0, "note one")).unwrap();
        assert_eq!(save_room(&mut r, Instant::now(), false), Saved::Nothing, "debounced");
        assert_eq!(save_room(&mut r, Instant::now(), true), Saved::Wrote);
        let back = YRoom::open(Backing::Doc(path));
        assert_eq!(back.text(MD_TEXT), "note one", "a new process loads the saved doc");
        assert!(!valid_doc_name("../x") && !valid_doc_name(".x") && !valid_doc_name("") && valid_doc_name("app:pricing-redesign:notes"));
    }

    #[test]
    fn a_markdown_room_is_the_file_both_ways() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("plan.md");
        std::fs::write(&f, "# Plan\n\nfirst\n").unwrap();
        let mut r = YRoom::open(Backing::Markdown(f.clone()));
        assert_eq!(r.text(MD_TEXT), "# Plan\n\nfirst\n", "the doc starts as the file");
        // A client edit is written to the file.
        let c = client();
        apply(&c, &r.state(None));
        r.apply(&edit(&c, 15, "second\n")).unwrap();
        assert_eq!(save_room(&mut r, Instant::now(), true), Saved::Wrote);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "# Plan\n\nfirst\nsecond\n");
        // Something else edits the file while a client is mid-edit elsewhere.
        r.apply(&edit(&c, 0, "<!-- live -->\n")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(&f, "# Plan\n\nfirst\nsecond\nthird from disk\n").unwrap();
        match save_room(&mut r, Instant::now(), false) {
            Saved::ReadBack(u) => apply(&c, &u),
            other => panic!("expected a read-back, got {other:?}"),
        }
        assert_eq!(r.text(MD_TEXT), "<!-- live -->\n# Plan\n\nfirst\nsecond\nthird from disk\n", "both changes kept");
        assert_eq!(text(&c), r.text(MD_TEXT), "the client got the disk change");
        assert_eq!(save_room(&mut r, Instant::now(), true), Saved::Wrote);
        assert!(std::fs::read_to_string(&f).unwrap().starts_with("<!-- live -->"));
    }

    #[test]
    fn a_save_names_who_edited_since_the_last_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = YRoom::open(Backing::Markdown(dir.path().join("n.md")));
        let c = client();
        apply(&c, &r.state(None));
        r.apply_from(&edit(&c, 0, "a"), "alice", &who("alice")).unwrap();
        r.apply_from(&edit(&c, 1, "b"), "bob", &who("bob")).unwrap();
        r.apply_from(&edit(&c, 2, "c"), "alice", &who("alice")).unwrap();
        assert_eq!(r.take_editors(), "alice,bob", "each editor once, in order");
        assert_eq!(r.take_editors(), "editor", "nobody since the save: the fallback");
    }

    #[test]
    fn members_hear_once_which_text_is_on_disk() {
        // The same numbers the page computes (_mdxTextHash in app.js).
        assert_eq!(text_hash(""), 2166136261);
        assert_eq!(text_hash("# P\n"), "# P\n".encode_utf16().fold(2166136261u32, |h, u| (h ^ u as u32).wrapping_mul(16777619)));
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("plan.md");
        std::fs::write(&f, "one\n").unwrap();
        let mut r = YRoom::open(Backing::Markdown(f.clone()));
        assert_eq!(r.newly_saved().unwrap()["h"], text_hash("one\n"));
        assert!(r.newly_saved().is_none(), "said once");
        let c = client();
        apply(&c, &r.state(None));
        r.apply(&edit(&c, 0, "zero ")).unwrap();
        assert!(r.newly_saved().is_none(), "typed is not saved");
        save_room(&mut r, Instant::now(), true);
        let told = r.newly_saved().unwrap();
        assert_eq!(told["h"], text_hash("zero one\n"));
        assert_eq!(told["etag"].as_str(), crate::api::file_viewer::current_etag(&f).as_deref(), "the version an ordinary save would name");
        assert!(YRoom::open(Backing::Memory).newly_saved().is_none());
    }

    #[test]
    fn a_bad_update_is_refused() {
        assert!(YRoom::open(Backing::Memory).apply(b"\xff\x00garbage").is_err());
    }

    #[test]
    fn line_edits_rebuild_the_new_text_and_leave_lines_between_alone() {
        for (a, b) in [("", "x\n"), ("x\n", ""), ("a\nb\nc\n", "a\nB\nc\n"), ("a\nb\nc\nd\n", "A\nb\nc\nD"),
            ("😀 one\ntwo\nthree 😀\n", "😃 one\ntwo\nzero\nthree 😃\n"), ("a\na\na\n", "a\na\n"), ("same", "same")] {
            let mut u: Vec<u16> = a.encode_utf16().collect();
            for (at, del, ins) in line_edits(a, b).into_iter().rev() {
                u.splice(at as usize..(at + del) as usize, ins.encode_utf16());
            }
            assert_eq!(String::from_utf16(&u).unwrap(), b, "{a:?} -> {b:?}");
        }
        assert_eq!(line_edits("a\nb\nc\nd\n", "A\nb\nc\nD\n").len(), 2, "two changes apart are two edits");
    }

    /// 2026-12-17: typing on line one was thrown away when a worker saved line
    /// four, because the merge needed everything above the change untouched.
    #[test]
    fn a_save_made_on_disk_never_drops_what_is_being_typed() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("plan.md");
        let src = "# Plan\n\nline one\nline two\nline three\nline four\n";
        let later = |n: u64| {
            let at = std::time::SystemTime::now() + std::time::Duration::from_secs(n);
            std::fs::File::options().write(true).open(&f).unwrap().set_modified(at).unwrap();
        };
        std::fs::write(&f, src).unwrap();
        let mut r = YRoom::open(Backing::Markdown(f.clone()));
        let c = client();
        apply(&c, &r.state(None));
        // Typed above, between and on the lines the other save changes.
        r.apply(&edit(&c, 8, "MINE ")).unwrap();
        std::fs::write(&f, src.replace("line two", "line two (theirs)").replace("line four", "line four (theirs)")).unwrap();
        later(10);
        match save_room(&mut r, Instant::now(), false) {
            Saved::ReadBack(u) => apply(&c, &u),
            other => panic!("expected a read-back, got {other:?}"),
        }
        let want = "# Plan\n\nMINE line one\nline two (theirs)\nline three\nline four (theirs)\n";
        assert_eq!(r.text(MD_TEXT), want);
        assert_eq!(text(&c), want, "every member has both");
        assert_eq!(save_room(&mut r, Instant::now(), true), Saved::Wrote);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), want, "and so does the file");
        // The same line on both sides: both are kept.
        r.apply(&edit(&c, 8, "AGAIN ")).unwrap();
        std::fs::write(&f, want.replace("MINE line one", "MINE line one, reworded")).unwrap();
        later(20);
        assert!(matches!(save_room(&mut r, Instant::now(), false), Saved::ReadBack(_)));
        assert!(r.text(MD_TEXT).contains("AGAIN MINE line one, reworded\n"), "{}", r.text(MD_TEXT));
        // Closing right after an outside save writes the merge, with no later pass.
        std::fs::write(&f, want.replace("line three", "line 3")).unwrap();
        later(30);
        save_room(&mut r, Instant::now(), true);
        let end = std::fs::read_to_string(&f).unwrap();
        assert!(end.contains("AGAIN") && end.contains("line 3\n"), "{end}");
    }

    fn touch(f: &Path, secs: u64) {
        let at = std::time::SystemTime::now() + std::time::Duration::from_secs(secs);
        std::fs::File::options().write(true).open(f).unwrap().set_modified(at).unwrap();
    }

    /// Owner's goal, 2026-12-23: a worker reads the file, a person types and
    /// the room saves it, and the worker writes the whole file back from what
    /// it read. The person's line was deleted, from every page and the file.
    #[test]
    fn a_stale_whole_file_write_keeps_text_the_room_already_saved() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("plan.md");
        let read = "# Plan\n\nline one\nline two\n";
        std::fs::write(&f, read).unwrap();
        let mut r = YRoom::open(Backing::Markdown(f.clone()));
        let c = client();
        apply(&c, &r.state(None));
        r.apply_from(&edit(&c, 17, "typed by a person\n"), "owner", &who("owner")).unwrap();
        assert_eq!(save_room(&mut r, Instant::now(), true), Saved::Wrote);
        std::fs::write(&f, read.replace("line two", "line two, by a worker")).unwrap();
        touch(&f, 10);
        match save_room(&mut r, Instant::now(), false) {
            Saved::ReadBack(u) => apply(&c, &u),
            other => panic!("expected a read-back, got {other:?}"),
        }
        let want = "# Plan\n\nline one\ntyped by a person\nline two, by a worker\n";
        assert_eq!(r.text(MD_TEXT), want);
        assert_eq!(text(&c), want, "every page has both");
        assert_eq!(save_room(&mut r, Instant::now(), true), Saved::Wrote);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), want, "and so does the file");
    }

    /// A room whose file was read, then typed in and saved.
    fn typed(f: &Path, read: &str, line: &str) -> YRoom {
        std::fs::write(f, read).unwrap();
        let mut r = YRoom::open(Backing::Markdown(f.to_path_buf()));
        let c = client();
        apply(&c, &r.state(None));
        r.apply_from(&edit(&c, read.encode_utf16().count() as u32, line), "owner", &who("owner")).unwrap();
        assert_eq!(save_room(&mut r, Instant::now(), true), Saved::Wrote);
        r
    }
    fn written(r: &mut YRoom, f: &Path, text: &str, secs: u64) -> String {
        std::fs::write(f, text).unwrap();
        touch(f, secs);
        save_room(r, Instant::now(), true);
        std::fs::read_to_string(f).unwrap()
    }

    #[test]
    fn a_writer_that_had_the_newest_text_may_change_and_delete_it() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("plan.md");
        let mut r = typed(&f, "one\ntwo\n", "typed\n");
        // It kept the typed line, so it had read it.
        assert_eq!(written(&mut r, &f, "ONE\ntwo\ntyped\n", 10), "ONE\ntwo\ntyped\n");
        // It reworded the typed line, and put one of its own above it.
        assert_eq!(written(&mut r, &f, "ONE\ntwo\nnew\ntyped, reworded\n", 15), "ONE\ntwo\nnew\ntyped, reworded\n");
        // A save that named the newest version deletes what it left out.
        expect_write(&f, b"ONE\ntwo\n", &who("owner"), true);
        assert_eq!(written(&mut r, &f, "ONE\ntwo\n", 20), "ONE\ntwo\n");
        // So does an edit tool that ran on the file as it is.
        let mut r = typed(&f, "one\ntwo\n", "typed\n");
        expect_tool_edit(&f, &crate::api::ledger::sha256_hex(b"one\ntwo\ntyped\n"));
        assert_eq!(written(&mut r, &f, "one\ntwo\nrewritten\n", 30), "one\ntwo\nrewritten\n");
    }

    #[test]
    fn a_stale_writer_writing_again_still_deletes_nothing_and_can_undo_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("plan.md");
        let mut r = typed(&f, "one\ntwo\n", "typed\n");
        assert_eq!(written(&mut r, &f, "one\n2\n", 10), "one\n2\ntyped\n");
        // Again, from its own last text, which never had the typed line.
        assert_eq!(written(&mut r, &f, "one\n2\nthree\n", 20), "one\n2\ntyped\nthree\n");
        // Two writes on disk with nothing typed between: the second is taken whole.
        let g = dir.path().join("own.md");
        std::fs::write(&g, "a\n").unwrap();
        let mut r = YRoom::open(Backing::Markdown(g.clone()));
        assert_eq!(written(&mut r, &g, "a\nb\n", 10), "a\nb\n");
        assert_eq!(written(&mut r, &g, "a\n", 20), "a\n");
    }

    #[test]
    fn a_closed_document_is_kept_only_while_it_guards_typed_text() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("plan.md");
        let mut rooms = HashMap::new();
        assert!(keep_closed(&mut rooms, "file:a", typed(&f, "one\n", "typed\n")));
        std::fs::write(&f, "ONE\n").unwrap();
        touch(&f, 10);
        let d = rooms.get_mut("file:a").unwrap();
        assert!(matches!(save_room(d, Instant::now(), false), Saved::ReadBack(_)));
        assert_eq!(d.text(MD_TEXT), "ONE\ntyped\n");
        drop_kept(&mut rooms);
        assert_eq!(rooms.len(), 1, "not dropped before the merge is saved");
        save_room(rooms.get_mut("file:a").unwrap(), Instant::now(), true);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "ONE\ntyped\n");
        rooms.get_mut("file:a").unwrap().past.clear();
        drop_kept(&mut rooms);
        assert!(rooms.is_empty());
        // Opened and never typed in: nothing to guard.
        assert!(!keep_closed(&mut rooms, "file:a", YRoom::open(Backing::Markdown(f))));
    }

    /// The record follows the doc through typing, an edit call, a merge from
    /// disk and text outside the first plane, and names each.
    #[test]
    fn every_way_into_a_document_reaches_its_record_with_its_author() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("plan.md");
        std::fs::write(&f, "one 😀\ntwo\nthree\n").unwrap();
        let mut r = YRoom::open(Backing::Markdown(f.clone()));
        let c = client();
        apply(&c, &r.state(None));
        r.apply_from(&edit(&c, 6, " typed"), "owner", &who("owner")).unwrap();
        r.edit(&[(17, 1, "T".into())], &Who { via: "doc_edit", ..who("worker:gtm") });
        assert_eq!(save_room(&mut r, Instant::now(), true), Saved::Wrote);
        assert_eq!(r.text(MD_TEXT), "one 😀 typed\ntwo\nThree\n");
        std::fs::write(&f, r.text(MD_TEXT).replace("two", "2")).unwrap();
        touch(&f, 10);
        expect_name(&f, Who::from_hook("gtm", "edit_tool"));
        assert!(matches!(save_room(&mut r, Instant::now(), false), Saved::ReadBack(_)));
        assert_eq!(r.pending_edits(), 3, "one each");
        assert_eq!(r.tracker.as_ref().unwrap().len(), r.text(MD_TEXT).encode_utf16().count());
        let Some(super::super::doc_edits::Job::Text(edits, _)) = r.settled_edits(Instant::now(), true) else { panic!("no edits") };
        let said = format!("{edits:?}");
        for w in ["one 😀 typed", "worker_hook:edit_tool", "doc_edit", "\"owner\""] {
            assert!(said.contains(w), "{w}: {said}");
        }
        assert_eq!(edits.len(), 3);
    }

    #[test]
    fn a_file_deleted_while_open_is_said_once_and_not_written_back() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("plan.md");
        std::fs::write(&f, "one\n").unwrap();
        let mut r = YRoom::open(Backing::Markdown(f.clone()));
        std::fs::remove_file(&f).unwrap();
        let t = Instant::now();
        let after = |ms| t + std::time::Duration::from_millis(ms);
        assert_eq!(save_room(&mut r, t, false), Saved::Nothing, "a replace is missing for a moment");
        assert_eq!(save_room(&mut r, after(2000), false), Saved::Gone);
        assert_eq!(save_room(&mut r, after(4000), false), Saved::Nothing, "said once");
        assert!(!f.exists());
        assert_eq!(save_room(&mut r, after(5000), true), Saved::Nothing, "nothing unsaved: closing does not bring it back");
        assert!(!f.exists());
    }
}
