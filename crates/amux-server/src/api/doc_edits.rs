//! Who changed what in a document: one row per burst of edits by one actor
//! (docs/design/document-edits.md, "The record").
//!
//! A file version says who saved a file and holds a joined list of names per
//! five minutes. This says "a worker wrote this paragraph and a person changed
//! it to that": the lines before and after, who made the change and how that
//! was proven, and who had written the text it replaced.
//!
//! - [`Tracker`] sits beside an open document's Yjs doc. It keeps the text with
//!   an author for every run of it, joins one actor's edits until a short idle,
//!   and hands over [`Raw`] edits. No I/O and no store: it runs under the rooms'
//!   lock.
//! - The recorder thread resolves who wrote the text a file already had when it
//!   was opened (from the last recorded authorship, then the kept file
//!   versions), redacts, bounds and inserts.
//!
//! Content is withheld (the row stays, `withheld` says why) for every file the
//! version store never keeps, and inside a private key block; other secrets are
//! masked by the message redactor. Append-only: a trigger refuses UPDATE, and
//! only retention (`AMUX_DOC_EDITS_RETAIN_DAYS`, 365) deletes. `AMUX_DOC_EDITS=off`
//! records nothing.

use super::doc_api::Who;
use super::rt_y::line_edits;
use crate::db::WriteOutcome;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// One actor's edits join into one burst until they pause this long.
const IDLE: Duration = Duration::from_secs(3);
/// A change found on disk waits this long for the hook that says who made it.
const DISK_IDLE: Duration = Duration::from_secs(10);
/// A burst that never pauses is recorded this often.
const LONGEST: Duration = Duration::from_secs(300);
/// Most text kept on each side of one edit.
const MAX_SIDE_BYTES: usize = 32 * 1024;
/// Most author runs kept for one file.
const MAX_RUNS: usize = 20_000;
/// File versions read to learn who wrote a file amux has no authorship for.
const MAX_VERSIONS: usize = 40;

pub(crate) const RETAIN_ENV: &str = "AMUX_DOC_EDITS_RETAIN_DAYS";
pub(crate) const RETAIN_DAYS: f64 = 365.0;

pub(crate) fn enabled() -> bool {
    !matches!(std::env::var("AMUX_DOC_EDITS").ok().map(|s| s.trim().to_ascii_lowercase()).as_deref(), Some("off" | "0" | "false" | "no"))
}

pub(crate) static RECORDED: AtomicU64 = AtomicU64::new(0);
pub(crate) static FAILED: AtomicU64 = AtomicU64::new(0);

// ── The tracker ─────────────────────────────────────────────────────────────

/// Where a run of text came from.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Src {
    /// In the file when it was opened, at this offset.
    Opened(u32),
    /// Written in this burst.
    By(u32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Run {
    len: u32,
    src: Src,
}

/// The text a document had when it was opened, and (once the recorder needs
/// it) who wrote each run of it.
#[derive(Debug)]
pub(crate) struct Opened {
    path: PathBuf,
    text: String,
    by: OnceLock<Vec<(u32, Author)>>,
}

/// Who wrote a run of text, as the record keeps it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Author {
    pub actor: String,
    pub proven_by: String,
}

impl Author {
    fn unknown() -> Self {
        Author { actor: "unattributed".into(), proven_by: "none".into() }
    }
    fn of(w: &Who) -> Self {
        // An unproven name is kept as what it claimed, never as the actor.
        match (&w.claimed, w.actor.as_str()) {
            (Some(c), "anonymous") => Author { actor: format!("anonymous ({c})"), proven_by: w.proven_by.clone() },
            _ => Author { actor: w.actor.clone(), proven_by: w.proven_by.clone() },
        }
    }
}

/// A run handed to the recorder: its source no longer needs the tracker.
#[derive(Debug, Clone)]
enum RawRun {
    Opened { at: u32, len: u32 },
    By { who: Author, len: u32 },
}

/// One edit, before it is resolved, redacted and stored.
#[derive(Debug, Clone)]
pub(crate) struct Raw {
    opened: Arc<Opened>,
    burst: String,
    who: Who,
    started: SystemTime,
    ended: SystemTime,
    line: u32,
    at: u32,
    before: String,
    after: String,
    /// The text it removed, by source.
    removed: Vec<RawRun>,
    /// For an insertion: whose line it went into.
    into: Option<RawRun>,
    in_key: bool,
    /// `inserted`, `replaced` or `removed`.
    kind: &'static str,
}

/// Who wrote each run of a document's text, at one version of it.
#[derive(Debug, Clone)]
pub(crate) struct Authorship {
    opened: Arc<Opened>,
    version: String,
    runs: Vec<RawRun>,
}

struct Hunk {
    /// Where its text is now.
    at: u32,
    len: u32,
    before: Vec<u16>,
    removed: Vec<Run>,
    into: Option<Src>,
}

struct Burst {
    /// Its index in `Tracker::bursts`, which `Src::By` names.
    id: String,
    who: Who,
    began: Instant,
    last: Instant,
    started: SystemTime,
    ended: SystemTime,
    hunks: Vec<Hunk>,
    open: bool,
}

pub(crate) struct Tracker {
    text: Vec<u16>,
    runs: Vec<Run>,
    bursts: Vec<Burst>,
    opened: Arc<Opened>,
    done: Vec<Raw>,
}

fn units(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}
fn string(u: &[u16]) -> String {
    String::from_utf16_lossy(u)
}
const NL: u16 = b'\n' as u16;

impl Tracker {
    pub(crate) fn new(path: &Path, text: &str) -> Self {
        let u = units(text);
        let runs = if u.is_empty() { vec![] } else { vec![Run { len: u.len() as u32, src: Src::Opened(0) }] };
        Tracker {
            text: u,
            runs,
            bursts: vec![],
            opened: Arc::new(Opened { path: path.to_path_buf(), text: text.to_string(), by: OnceLock::new() }),
            done: vec![],
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.text.len()
    }

    /// Bursts not recorded yet.
    pub(crate) fn pending(&self) -> usize {
        self.bursts.iter().filter(|b| b.open && !b.hunks.is_empty()).count() + self.done.len()
    }

    /// The burst `who` is in, or a new one. Typing joins; an edit call or a
    /// change on disk is an act of its own, with its own request.
    fn burst(&mut self, who: &Who, now: Instant) -> u32 {
        if who.via == "room" {
            if let Some(i) = self.bursts.iter().rposition(|b| b.open && b.who == *who) {
                return i as u32;
            }
        }
        let t = SystemTime::now();
        self.bursts.push(Burst { id: burst_id(), who: who.clone(), began: now, last: now, started: t, ended: t, hunks: vec![], open: true });
        (self.bursts.len() - 1) as u32
    }

    /// `changes` (in order, against the text as it is) were made by `who`.
    pub(crate) fn change(&mut self, changes: &[super::doc_merge::Change], who: &Who, now: Instant) {
        if changes.is_empty() {
            return;
        }
        let b = self.burst(who, now);
        // Last first, so the earlier offsets stay true.
        for (at, del, ins) in changes.iter().rev() {
            self.splice(b, *at, *del, &units(ins));
        }
        let burst = &mut self.bursts[b as usize];
        burst.last = now;
        burst.ended = SystemTime::now();
    }

    fn splice(&mut self, b: u32, at: u32, del: u32, ins: &[u16]) {
        let end = (at + del).min(self.text.len() as u32);
        let at = at.min(end);
        let shift = |x: u32| (i64::from(x) + ins.len() as i64 - i64::from(end - at)) as u32;
        // Another actor changing what a burst wrote: that edit is over, and is
        // recorded with the text it left.
        for i in 0..self.bursts.len() {
            if i as u32 == b || !self.bursts[i].open {
                continue;
            }
            let hunks = std::mem::take(&mut self.bursts[i].hunks);
            let mut keep = Vec::with_capacity(hunks.len());
            for mut h in hunks {
                if end <= h.at {
                    h.at = shift(h.at);
                    keep.push(h);
                } else if at >= h.at + h.len {
                    keep.push(h);
                } else {
                    self.finish(i, h);
                }
            }
            self.bursts[i].hunks = keep;
        }
        let gone = self.cut(at, end);
        let into = (at == end).then(|| self.line_author(at, b)).flatten();
        // Edits to one line are one edit, so the record reads as a line.
        let hunks = std::mem::take(&mut self.bursts[b as usize].hunks);
        let (mut near, mut rest): (Vec<Hunk>, Vec<Hunk>) = hunks.into_iter().partition(|h| self.same_line(h.at, h.at + h.len, at, end));
        near.sort_by_key(|h| h.at);
        let from = near.first().map_or(at, |h| h.at.min(at));
        let to = near.last().map_or(end, |h| (h.at + h.len).max(end));
        let mut before = Vec::new();
        let mut removed = Vec::new();
        let mut first_into = None;
        let mut x = from;
        for h in near {
            before.extend_from_slice(&self.text[x as usize..h.at as usize]);
            before.extend_from_slice(&h.before);
            x = h.at + h.len;
            removed.extend(h.removed);
            first_into = first_into.or(h.into);
        }
        before.extend_from_slice(&self.text[x as usize..to as usize]);
        removed.extend(gone.into_iter().filter(|r| r.src != Src::By(b)));
        for h in rest.iter_mut().filter(|h| h.at >= end) {
            h.at = shift(h.at);
        }
        rest.push(Hunk { at: from, len: shift(to) - from, before, removed, into: first_into.or(into) });
        self.bursts[b as usize].hunks = rest;
        self.text.splice(at as usize..end as usize, ins.iter().copied());
        self.put(at, end, ins.len() as u32, Src::By(b));
    }

    /// Whether two ranges touch, or have no line break between them.
    fn same_line(&self, a0: u32, a1: u32, b0: u32, b1: u32) -> bool {
        let (x, y) = if a0 <= b0 { (a1, b0) } else { (b1, a0) };
        x >= y || !self.text[x as usize..y as usize].contains(&NL)
    }

    /// The runs between two offsets.
    fn cut(&self, from: u32, to: u32) -> Vec<Run> {
        let mut out = Vec::new();
        let mut x = 0;
        for r in &self.runs {
            let (a, z) = (x.max(from), (x + r.len).min(to));
            if a < z {
                out.push(Run { len: z - a, src: ahead(r.src, a - x) });
            }
            x += r.len;
            if x >= to {
                break;
            }
        }
        out
    }

    /// Whose text shares the line at `at`, if someone other than `b` wrote it.
    fn line_author(&self, at: u32, b: u32) -> Option<Src> {
        let near = |i: u32| {
            let i = i as usize;
            (i < self.text.len() && self.text[i] != NL).then(|| self.cut(i as u32, i as u32 + 1)[0].src)
        };
        let left = at.checked_sub(1).and_then(near);
        left.or_else(|| near(at)).filter(|s| *s != Src::By(b))
    }

    fn put(&mut self, from: u32, to: u32, len: u32, src: Src) {
        let total: u32 = self.runs.iter().map(|r| r.len).sum();
        let mut out = self.cut(0, from);
        if len > 0 {
            out.push(Run { len, src });
        }
        out.extend(self.cut(to, total));
        let mut joined: Vec<Run> = Vec::with_capacity(out.len());
        for r in out {
            match joined.last_mut() {
                Some(l) if ahead(l.src, l.len) == r.src => l.len += r.len,
                _ => joined.push(r),
            }
        }
        self.runs = joined;
    }

    fn raw(&self, r: Run) -> RawRun {
        match r.src {
            Src::Opened(at) => RawRun::Opened { at, len: r.len },
            Src::By(b) => RawRun::By { who: Author::of(&self.bursts[b as usize].who), len: r.len },
        }
    }

    /// Turn one hunk of burst `b` into an edit, with whole lines on each side.
    fn finish(&mut self, b: usize, h: Hunk) {
        let (from, to) = (h.at as usize, (h.at + h.len) as usize);
        let after = &self.text[from..to];
        if h.before == after {
            return; // typed and taken back
        }
        let start = self.text[..from].iter().rposition(|c| *c == NL).map_or(0, |i| i + 1);
        let whole = |t: &[u16]| t.last().is_none_or(|c| *c == NL);
        let whole_lines = start == from && whole(&h.before) && whole(after);
        let end = if whole_lines {
            to
        } else {
            self.text[to..].iter().position(|c| *c == NL).map_or(self.text.len(), |i| to + i)
        };
        let side = |mid: &[u16]| string(&[&self.text[start..from], mid, &self.text[to..end]].concat());
        let burst = &self.bursts[b];
        let e = Raw {
            opened: self.opened.clone(),
            burst: burst.id.clone(),
            who: burst.who.clone(),
            started: burst.started,
            ended: burst.ended,
            line: self.text[..start].iter().filter(|c| **c == NL).count() as u32 + 1,
            at: start as u32,
            before: side(&h.before),
            after: side(after),
            removed: h.removed.iter().map(|r| self.raw(*r)).collect(),
            // A line put between two others went into neither.
            into: h.into.filter(|_| !whole_lines).map(|s| self.raw(Run { len: 0, src: s })),
            kind: match (h.removed.is_empty(), self.cut(h.at, h.at + h.len).iter().any(|r| r.src == Src::By(b as u32))) {
                (true, _) => "inserted",
                (false, true) => "replaced",
                (false, false) => "removed",
            },
            in_key: in_private_key(&string(&self.text[..start])),
        };
        self.done.push(e);
    }

    /// The edits whose burst has ended by `now` (all of them when `all`), and
    /// who wrote the text as it now stands when there are any.
    pub(crate) fn settled(&mut self, now: Instant, all: bool) -> Option<Job> {
        for i in 0..self.bursts.len() {
            let b = &self.bursts[i];
            let idle = if b.who.via == "disk" { DISK_IDLE } else { IDLE };
            if !b.open || !(all || now.duration_since(b.last) >= idle || now.duration_since(b.began) >= LONGEST) {
                continue;
            }
            self.bursts[i].open = false;
            for h in std::mem::take(&mut self.bursts[i].hunks) {
                self.finish(i, h);
            }
        }
        if self.done.is_empty() {
            return None;
        }
        let version = super::doc_api::version_of(&string(&self.text));
        let runs = self.runs.iter().map(|r| self.raw(*r)).collect();
        Some(Job::Text(std::mem::take(&mut self.done), Authorship { opened: self.opened.clone(), version, runs }))
    }

    /// A worker's hook says it wrote this file: name it on the change just
    /// found on disk. False when there is none waiting for a name.
    pub(crate) fn name_disk_change(&mut self, who: &Who, now: Instant) -> bool {
        let Some(b) = self.bursts.iter_mut().rev().find(|b| b.open && b.who.via == "disk" && b.who.actor == UNATTRIBUTED
            && now.duration_since(b.began) < DISK_IDLE) else { return false };
        b.who = who.clone();
        true
    }
}

pub(crate) const UNATTRIBUTED: &str = "unattributed";

fn ahead(src: Src, by: u32) -> Src {
    match src {
        Src::Opened(at) => Src::Opened(at + by),
        s => s,
    }
}

fn burst_id() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let t = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_micros()).unwrap_or(0);
    format!("{t:x}-{:x}", N.fetch_add(1, Ordering::Relaxed))
}

/// Whether text that follows `before` is inside a private key block: a key
/// changed a line at a time never shows the marker the redactor looks for.
fn in_private_key(before: &str) -> bool {
    match before.rfind("PRIVATE KEY-----") {
        Some(i) => before[..i].rfind("-----").is_some_and(|m| before[m..i].starts_with("-----BEGIN")),
        None => false,
    }
}

// ── The recorder ────────────────────────────────────────────────────────────

static STORE: OnceLock<crate::db::SharedStore> = OnceLock::new();

/// Called once by the router; the rooms hold no server state of their own.
pub fn install_store(store: crate::db::SharedStore) {
    if STORE.set(store).is_err() {
        tracing::debug!("store already installed; keeping the first");
    }
}

/// What the recorder is handed.
pub(crate) enum Job {
    Text(Vec<Raw>, Authorship),
    Op(Box<Op>),
}

/// One operation an app made on its own document, as the app describes it.
/// amux stores it and never reads inside it (realtime-rooms.md, "An app that
/// records its edits").
pub(crate) struct Op {
    pub path: PathBuf,
    pub who: Who,
    /// The app's document kind: `sheet`, `slides`, ...
    pub doc_kind: String,
    pub op: Value,
}

/// A document kind is a short lowercase word, and never `text`, which is ours.
pub(crate) fn valid_doc_kind(k: &str) -> bool {
    k != "text" && (1..=32).contains(&k.len()) && k.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn insert_op(conn: &Connection, o: &Op) -> rusqlite::Result<()> {
    let withheld = super::versions::never_store_reason(&o.path);
    let mut op = o.op.clone();
    let masked = super::session_verbs::redact_json_secrets(&mut op);
    let text = op.to_string();
    let too_big = text.len() > MAX_SIDE_BYTES;
    let ts = secs(SystemTime::now());
    conn.execute(
        "INSERT INTO doc_edits (path, burst, started_at, ts, actor, proven_by, claimed, on_behalf_of, via, trace_id, request_id,
            doc_kind, kind, op, truncated, redactions, withheld)
         VALUES (?1,?2,?3,?3,?4,?5,?6,?7,?8,?9,?10,?11,'op',?12,?13,?14,?15)",
        params![
            o.path.to_string_lossy(), burst_id(), ts, o.who.actor, o.who.proven_by, o.who.claimed, o.who.on_behalf_of, o.who.via,
            o.who.trace_id, o.who.request_id, o.doc_kind, (withheld.is_none() && !too_big).then_some(text), too_big as i64, masked as i64, withheld
        ],
    )?;
    Ok(())
}

/// Hand settled edits to the recorder. Never blocks and never fails a caller.
pub(crate) fn record(jobs: Vec<Job>) {
    if jobs.is_empty() || STORE.get().is_none() {
        return;
    }
    static TX: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Job>();
        // One thread, so a file's edits are stored in the order they were made.
        let started = std::thread::Builder::new().name("doc-edits".into()).spawn(move || {
            for job in rx {
                store_job(job);
            }
        });
        if let Err(e) = started {
            tracing::warn!(error = %e, verdict = "doc_edits_no_recorder", "document edits will not be recorded");
        }
        Mutex::new(tx)
    });
    let tx = tx.lock().unwrap_or_else(|p| p.into_inner());
    for job in jobs {
        let n = job.count();
        if tx.send(job).is_err() {
            FAILED.fetch_add(n, Ordering::Relaxed);
        }
    }
}

impl Job {
    fn count(&self) -> u64 {
        match self {
            Job::Text(edits, _) => edits.len() as u64,
            Job::Op(_) => 1,
        }
    }
    fn path(&self) -> &Path {
        match self {
            Job::Text(_, a) => &a.opened.path,
            Job::Op(o) => &o.path,
        }
    }
}

fn store_job(job: Job) {
    let Some(store) = STORE.get() else { return };
    let (n, path) = (job.count(), job.path().to_path_buf());
    if let Job::Text(_, a) = &job {
        a.opened.by.get_or_init(|| match store.read() {
            Ok(c) => authors_at_open(&c, &a.opened),
            Err(_) => vec![],
        });
    }
    let done = store.write(move |conn| {
        match &job {
            Job::Text(edits, authorship) => {
                for e in edits {
                    insert(conn, e)?;
                }
                keep_authorship(conn, authorship)?;
            }
            Job::Op(o) => insert_op(conn, o)?,
        }
        Ok(WriteOutcome { applied: true, events: vec![] })
    });
    match done {
        Ok(_) => {
            RECORDED.fetch_add(n, Ordering::Relaxed);
            tracing::debug!(path = %path.display(), n, verdict = "doc_edits_recorded", measured = true, n_considered = n, "document edits recorded");
        }
        Err(e) => {
            FAILED.fetch_add(n, Ordering::Relaxed);
            tracing::warn!(path = %path.display(), n, error = %e, verdict = "doc_edits_not_recorded", measured = true, n_considered = n,
                "document edits could not be recorded; the document itself is saved");
        }
    }
}

fn secs(t: SystemTime) -> f64 {
    t.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Text fit to keep: secrets masked, then bounded. (text, masked, cut short)
fn keepable(s: &str) -> (String, usize, bool) {
    let (mut t, n) = super::session_verbs::redact_secrets_counted(s);
    let cut = t.len() > MAX_SIDE_BYTES;
    if cut {
        let mut end = MAX_SIDE_BYTES;
        while !t.is_char_boundary(end) {
            end -= 1;
        }
        t.truncate(end);
    }
    (t, n, cut)
}

/// Characters per author, most first.
fn tally(opened: &Opened, runs: &[RawRun]) -> Vec<(Author, u32)> {
    let mut out: Vec<(Author, u32)> = Vec::new();
    let mut add = |a: &Author, n: u32| match out.iter_mut().find(|(x, _)| x == a) {
        Some((_, m)) => *m += n,
        None => out.push((a.clone(), n)),
    };
    for r in runs {
        match r {
            RawRun::By { who, len } => add(who, *len),
            RawRun::Opened { at, len } => opened_authors(opened, *at, *len).iter().for_each(|(a, n)| add(a, *n)),
        }
    }
    out.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    out
}

/// Who wrote `len` units of the opened text from `at`. A length of 0 asks
/// about the one place.
fn opened_authors(opened: &Opened, at: u32, len: u32) -> Vec<(Author, u32)> {
    let (from, to) = (at, at + len.max(1));
    let mut out = Vec::new();
    let mut x = 0;
    for (n, a) in opened.by.get().map(Vec::as_slice).unwrap_or_default() {
        let (s, e) = (x.max(from), (x + n).min(to));
        if s < e {
            out.push((a.clone(), if len == 0 { 0 } else { e - s }));
        }
        x += n;
    }
    if out.is_empty() {
        out.push((Author::unknown(), len));
    }
    out
}

fn insert(conn: &Connection, e: &Raw) -> rusqlite::Result<()> {
    let prev = tally(&e.opened, &e.removed);
    let into = e.into.as_ref().map(|r| tally(&e.opened, std::slice::from_ref(r))).unwrap_or_default();
    // The worker whose text this changed: most of what it removed, else the
    // line it was put into.
    let worker = prev.iter().chain(&into).map(|(a, _)| a).find(|a| a.actor.starts_with("worker:"));
    let withheld = super::versions::never_store_reason(&e.opened.path).or(e.in_key.then_some("inside a private key"));
    let ((before, n1, c1), (after, n2, c2)) = if withheld.is_some() { Default::default() } else { (keepable(&e.before), keepable(&e.after)) };
    let list = |v: &[(Author, u32)]| {
        json!(v.iter().map(|(a, n)| json!({"actor": a.actor, "proven_by": a.proven_by, "chars": n})).collect::<Vec<_>>()).to_string()
    };
    conn.execute(
        "INSERT INTO doc_edits (path, burst, started_at, ts, actor, proven_by, claimed, on_behalf_of, via, trace_id, request_id,
            line, at_utf16, kind, before_text, after_text, truncated, redactions, withheld, prev_authors, into_authors, prev_worker, prev_worker_proven_by)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23)",
        params![
            e.opened.path.to_string_lossy(), e.burst, secs(e.started), secs(e.ended), e.who.actor, e.who.proven_by, e.who.claimed,
            e.who.on_behalf_of, e.who.via, e.who.trace_id, e.who.request_id, e.line, e.at, e.kind,
            withheld.is_none().then_some(before), withheld.is_none().then_some(after), (c1 || c2) as i64, (n1 + n2) as i64, withheld,
            list(&prev), list(&into), worker.map(|a| &a.actor), worker.map(|a| &a.proven_by)
        ],
    )?;
    Ok(())
}

// ── Who wrote the text a file already had ───────────────────────────────────

/// Lengths and names only, never text.
fn keep_authorship(conn: &Connection, a: &Authorship) -> rusqlite::Result<()> {
    let mut who: Vec<Author> = Vec::new();
    let mut runs: Vec<(u32, usize)> = Vec::new();
    for r in &a.runs {
        let parts = match r {
            RawRun::By { who, len } => vec![(who.clone(), *len)],
            RawRun::Opened { at, len } => opened_authors(&a.opened, *at, *len),
        };
        for (author, len) in parts {
            let i = who.iter().position(|w| *w == author).unwrap_or_else(|| {
                who.push(author);
                who.len() - 1
            });
            match runs.last_mut() {
                Some((n, j)) if *j == i => *n += len,
                _ => runs.push((len, i)),
            }
        }
    }
    if runs.len() > MAX_RUNS {
        tracing::warn!(path = %a.opened.path.display(), runs = runs.len(), verdict = "doc_authorship_too_fragmented", measured = true,
            n_considered = runs.len(), "a document has too many author runs to keep; the next open reads them from its versions");
        return Ok(());
    }
    conn.execute(
        "INSERT INTO doc_authorship (path, version, spans, ts) VALUES (?1,?2,?3,?4)
         ON CONFLICT(path) DO UPDATE SET version=excluded.version, spans=excluded.spans, ts=excluded.ts",
        params![a.opened.path.to_string_lossy(), a.version, json!({"who": who, "runs": runs}).to_string(), secs(SystemTime::now())],
    )?;
    Ok(())
}

/// Lengths of text and who wrote each, in order.
type Runs = Vec<(u32, Author)>;

fn kept_authorship(conn: &Connection, path: &Path) -> Option<(String, f64, Runs)> {
    let (version, ts, spans): (String, f64, String) = conn
        .query_row("SELECT version, ts, spans FROM doc_authorship WHERE path=?1", [path.to_string_lossy()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()
        .ok()??;
    let v: Value = serde_json::from_str(&spans).ok()?;
    let who: Vec<Author> = serde_json::from_value(v["who"].clone()).ok()?;
    let runs: Vec<(u32, usize)> = serde_json::from_value(v["runs"].clone()).ok()?;
    let runs = runs.into_iter().map(|(n, i)| Some((n, who.get(i)?.clone()))).collect::<Option<Vec<_>>>()?;
    Some((version, ts, runs))
}

fn push_run(out: &mut Vec<(u32, Author)>, n: u32, a: &Author) {
    match out.last_mut() {
        _ if n == 0 => {}
        Some((m, b)) if b == a => *m += n,
        _ => out.push((n, a.clone())),
    }
}

/// `text` as runs, after it became `next` at `author`'s hand.
fn rewritten(text: &str, mut runs: std::collections::VecDeque<(u32, Author)>, next: &str, author: &Author) -> Vec<(u32, Author)> {
    let mut out = Vec::new();
    // Move `n` units off the front of `runs`, keeping them or not.
    let mut take = |out: &mut Vec<(u32, Author)>, mut n: u32, keep: bool| {
        while let (true, Some((have, a))) = (n > 0, runs.front_mut()) {
            let k = n.min(*have);
            if keep {
                push_run(out, k, a);
            }
            *have -= k;
            n -= k;
            if *have == 0 {
                runs.pop_front();
            }
        }
    };
    let mut x = 0;
    for (at, del, ins) in line_edits(text, next) {
        take(&mut out, at - x, true);
        take(&mut out, del, false);
        push_run(&mut out, super::doc_merge::units(&ins), author);
        x = at + del;
    }
    take(&mut out, u32::MAX, true);
    out
}

/// Who a kept file version is by. Its name was not proven when it was kept,
/// and `proven_by` says where it comes from.
fn version_author(v: &super::versions::KeptText) -> Author {
    let actor = match v.actor.as_str() {
        UNATTRIBUTED => return Author::unknown(),
        a if a.contains([':', ',']) || matches!(a, "owner" | "dashboard" | "editor") => a.to_string(),
        a => format!("worker:{a}"),
    };
    Author { actor, proven_by: format!("file_version:{}", v.source) }
}

/// Who wrote each run of the text a document was opened with.
fn authors_at_open(conn: &Connection, o: &Opened) -> Vec<(u32, Author)> {
    let mut at: (String, Vec<(u32, Author)>) = (String::new(), Vec::new());
    let mut since = f64::MIN;
    if let Some((version, ts, runs)) = kept_authorship(conn, &o.path) {
        if version == super::doc_api::version_of(&o.text) {
            return runs;
        }
        if let Some(t) = super::versions::text_by_sha(&o.path, &version) {
            at = (t, runs);
            since = ts;
        }
    }
    for v in super::versions::kept_texts(&o.path, since, MAX_VERSIONS) {
        // The oldest text of a longer history is not all by whoever saved it.
        let by = if at.0.is_empty() && !v.first { Author::unknown() } else { version_author(&v) };
        let runs = rewritten(&at.0, std::mem::take(&mut at.1).into(), &v.text, &by);
        at = (v.text, runs);
    }
    rewritten(&at.0, at.1.into(), &o.text, &Author::unknown())
}

// ── Reading ─────────────────────────────────────────────────────────────────

/// A person changed or removed text a worker wrote. One row of the record, for
/// the decision record that learns from what people correct.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct Correction {
    pub edit_id: i64,
    pub ts: f64,
    pub path: String,
    pub line: i64,
    /// `owner` or `member:<email>`, proven.
    pub person: String,
    pub proven_by: String,
    /// `worker:<name>`, and how amux knows it wrote the text.
    pub worker: String,
    pub worker_proven_by: String,
    /// `replaced`, `removed`, or `inserted` into the worker's line.
    pub kind: String,
    pub before: String,
    pub after: String,
}

const BY_A_PERSON: &str = "proven_by IN ('owner_credential','member_session')";

/// Every [`Correction`] recorded after `after_id`, oldest first. Edits whose
/// content was withheld are left out: there is nothing to learn from them.
pub(crate) fn corrections(conn: &Connection, after_id: i64, path: Option<&str>, limit: i64) -> rusqlite::Result<Vec<Correction>> {
    conn.prepare(&format!(
        "SELECT id, ts, path, line, actor, proven_by, prev_worker, prev_worker_proven_by, kind, before_text, after_text FROM doc_edits
         WHERE id > ?1 AND prev_worker IS NOT NULL AND withheld IS NULL AND {BY_A_PERSON} AND (?2 IS NULL OR path = ?2) ORDER BY id LIMIT ?3"
    ))?
    .query_map(params![after_id, path, limit], |r| {
        Ok(Correction {
            edit_id: r.get(0)?, ts: r.get(1)?, path: r.get(2)?, line: r.get(3)?, person: r.get(4)?, proven_by: r.get(5)?,
            worker: r.get(6)?, worker_proven_by: r.get(7)?, kind: r.get(8)?, before: r.get(9)?, after: r.get(10)?,
        })
    })?
    .collect()
}

/// Edits of one file, by one actor, or both, newest first; and how many match.
pub(crate) fn list(conn: &Connection, path: Option<&str>, actor: Option<&str>, before_id: i64, limit: i64) -> rusqlite::Result<(Vec<Value>, i64)> {
    const WHERE: &str = "(?1 IS NULL OR path = ?1) AND (?2 IS NULL OR actor = ?2 OR on_behalf_of = ?2)";
    let n = conn.query_row(&format!("SELECT COUNT(*) FROM doc_edits WHERE {WHERE}"), params![path, actor], |r| r.get(0))?;
    let authors = |s: String| serde_json::from_str::<Value>(&s).unwrap_or(Value::Null);
    let rows = conn
        .prepare(&format!(
            "SELECT id, path, burst, started_at, ts, actor, proven_by, claimed, on_behalf_of, via, trace_id, request_id, line, at_utf16,
                    kind, before_text, after_text, truncated, redactions, withheld, prev_authors, into_authors, doc_kind, op
             FROM doc_edits WHERE {WHERE} AND id < ?3 ORDER BY id DESC LIMIT ?4"
        ))?
        .query_map(params![path, actor, before_id, limit], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "path": r.get::<_, String>(1)?, "burst": r.get::<_, String>(2)?,
                "started_at": r.get::<_, f64>(3)?, "ts": r.get::<_, f64>(4)?, "actor": r.get::<_, String>(5)?,
                "proven_by": r.get::<_, String>(6)?, "claimed": r.get::<_, Option<String>>(7)?,
                "on_behalf_of": r.get::<_, Option<String>>(8)?, "via": r.get::<_, String>(9)?,
                "trace_id": r.get::<_, Option<String>>(10)?, "request_id": r.get::<_, Option<String>>(11)?,
                "line": r.get::<_, Option<i64>>(12)?, "at": r.get::<_, Option<i64>>(13)?, "kind": r.get::<_, String>(14)?,
                "before": r.get::<_, Option<String>>(15)?, "after": r.get::<_, Option<String>>(16)?,
                "truncated": r.get::<_, i64>(17)? != 0, "redactions": r.get::<_, i64>(18)?,
                "withheld": r.get::<_, Option<String>>(19)?,
                "previous_authors": authors(r.get(20)?), "inserted_into": authors(r.get(21)?),
                "doc_kind": r.get::<_, String>(22)?, "op": r.get::<_, Option<String>>(23)?.map(authors),
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((rows, n))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(actor: &str, via: &'static str) -> Who {
        let proven_by = match actor {
            "owner" => "owner_credential",
            a if a.starts_with("worker:") => "worker_token",
            _ => "none",
        };
        Who { actor: actor.into(), proven_by: proven_by.into(), claimed: None, on_behalf_of: None, trace_id: None, request_id: None, name: actor.into(), via }
    }

    fn at(t: &Tracker, find: &str) -> u32 {
        let s = string(&t.text);
        units(&s[..s.find(find).unwrap()]).len() as u32
    }
    fn say(t: &mut Tracker, w: &Who, find: &str, put: &str, now: Instant) {
        let from = at(t, find);
        let c: Vec<_> = line_edits(find, put).into_iter().map(|(a, d, i)| (from + a, d, i)).collect();
        t.change(&c, w, now);
    }
    fn db() -> Connection {
        crate::db::migrate::test_memdb_pub()
    }
    fn keep(c: &Connection, t: &mut Tracker, now: Instant, all: bool) -> usize {
        let Some(Job::Text(edits, a)) = t.settled(now, all) else { return 0 };
        a.opened.by.get_or_init(|| authors_at_open(c, &a.opened));
        edits.iter().for_each(|e| insert(c, e).unwrap());
        keep_authorship(c, &a).unwrap();
        edits.len()
    }

    #[test]
    fn a_person_correcting_a_workers_paragraph_is_one_record_with_both_texts() {
        let (c, t0) = (db(), Instant::now());
        let p = Path::new("/w/plan.md");
        let mut t = Tracker::new(p, "# Plan\n\nend\n");
        t.change(&[(8, 0, "We will ship on teh first.\n".into())], &who("worker:gtm", "doc_edit"), t0);
        // Typed a letter at a time, with a word taken out along the way.
        let owner = who("owner", "room");
        say(&mut t, &owner, "teh", "th", t0);
        say(&mut t, &owner, "th f", "the f", t0 + Duration::from_secs(1));
        say(&mut t, &owner, "ship", "launch", t0 + Duration::from_secs(3));
        assert_eq!(keep(&c, &mut t, t0 + Duration::from_secs(4), false), 1, "the worker's burst is over; the owner's is not");
        assert_eq!(keep(&c, &mut t, t0 + Duration::from_secs(7), false), 1);
        let (rows, n) = list(&c, Some("/w/plan.md"), None, i64::MAX, 10).unwrap();
        assert_eq!(n, 2);
        assert_eq!((rows[1]["actor"].as_str(), rows[1]["kind"].as_str(), rows[1]["before"].as_str(), rows[1]["after"].as_str()),
            (Some("worker:gtm"), Some("inserted"), Some(""), Some("We will ship on teh first.\n")));
        let fix = corrections(&c, 0, None, 10).unwrap();
        assert_eq!(fix.len(), 1);
        assert_eq!((fix[0].person.as_str(), fix[0].worker.as_str(), fix[0].kind.as_str(), fix[0].line), ("owner", "worker:gtm", "replaced", 3));
        assert_eq!((fix[0].before.as_str(), fix[0].after.as_str()), ("We will ship on teh first.", "We will launch on the first."));
        assert!(corrections(&c, fix[0].edit_id, None, 10).unwrap().is_empty(), "read on from the last one seen");
    }

    #[test]
    fn what_a_person_does_to_a_persons_text_or_a_worker_to_a_workers_is_not_a_correction() {
        let (c, t0) = (db(), Instant::now());
        let mut t = Tracker::new(Path::new("/w/a.md"), "");
        t.change(&[(0, 0, "by the owner\nby a worker\n".into())], &who("owner", "room"), t0);
        say(&mut t, &who("worker:a", "doc_edit"), "by a worker", "written by a", t0);
        say(&mut t, &who("worker:b", "doc_edit"), "written by a", "b was here", t0);
        say(&mut t, &who("owner", "room"), "by the owner", "mine", t0 + Duration::from_secs(1));
        keep(&c, &mut t, t0, true);
        assert!(corrections(&c, 0, None, 10).unwrap().is_empty());
        // Removing a worker's line, and writing into one, both are.
        say(&mut t, &who("owner", "room"), "b was here", "b was not here", t0);
        keep(&c, &mut t, t0, true);
        say(&mut t, &who("owner", "room"), "b was not here\n", "", t0);
        keep(&c, &mut t, t0, true);
        let got: Vec<(String, String, String)> = corrections(&c, 0, None, 10).unwrap().into_iter().map(|x| (x.kind, x.before, x.after)).collect();
        assert_eq!(got, vec![
            ("inserted".into(), "b was here".into(), "b was not here".into()),
            ("removed".into(), "b was not here\n".into(), "".into()),
        ]);
    }

    #[test]
    fn someone_else_changing_the_same_words_closes_the_first_edit_as_it_stood() {
        let (c, t0) = (db(), Instant::now());
        let mut t = Tracker::new(Path::new("/w/a.md"), "one\ntwo\nthree\n");
        say(&mut t, &who("owner", "room"), "two", "2", t0);
        say(&mut t, &who("member:ann@x.com", "room"), "one\n", "", t0);
        say(&mut t, &who("member:ann@x.com", "room"), "2", "zwei", t0);
        keep(&c, &mut t, t0, true);
        let (rows, _) = list(&c, None, Some("owner"), i64::MAX, 10).unwrap();
        assert_eq!((rows.len(), rows[0]["before"].as_str(), rows[0]["after"].as_str()), (1, Some("two"), Some("2")));
        let (rows, _) = list(&c, None, Some("member:ann@x.com"), i64::MAX, 10).unwrap();
        let texts: Vec<_> = rows.iter().map(|r| (r["before"].as_str().unwrap(), r["after"].as_str().unwrap(), r["previous_authors"][0]["actor"].as_str().unwrap())).collect();
        assert!(texts.contains(&("2", "zwei", "owner")) || texts.iter().any(|t| t.0.contains('2') && t.1.contains("zwei")), "{texts:?}");
        // Typed and taken back is nothing.
        t.change(&[(0, 0, "x".into())], &who("owner", "room"), t0);
        t.change(&[(0, 1, "".into())], &who("owner", "room"), t0);
        assert_eq!(keep(&c, &mut t, t0, true), 0);
    }

    #[test]
    fn authorship_is_carried_to_the_next_time_the_file_is_opened() {
        let (c, t0) = (db(), Instant::now());
        let p = Path::new("/w/again.md");
        let mut t = Tracker::new(p, "old\n");
        t.change(&[(4, 0, "a worker's line\n".into())], &who("worker:gtm", "doc_edit"), t0);
        keep(&c, &mut t, t0, true);
        let mut t = Tracker::new(p, "old\na worker's line\n");
        say(&mut t, &who("owner", "room"), "old", "new", t0);
        say(&mut t, &who("owner", "room"), "worker's", "person's", t0);
        keep(&c, &mut t, t0, true);
        let got: Vec<_> = corrections(&c, 0, Some("/w/again.md"), 10).unwrap().into_iter().map(|x| (x.before, x.after)).collect();
        assert_eq!(got, vec![("a worker's line".to_string(), "a person's line".to_string())], "the first line was nobody's");
    }

    /// Workers have written files directly until now: their kept versions say
    /// which lines are theirs.
    #[test]
    fn a_file_with_only_kept_versions_still_knows_a_workers_text() {
        let (store, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        super::super::versions::set_test_root(store.path());
        let p = super::super::fs::resolve_nonstrict(&dir.path().join("w.md"));
        std::fs::write(&p, "by hand\n").unwrap();
        super::super::versions::record_pre_image(&p);
        std::fs::write(&p, "by hand\nby the worker\n").unwrap();
        super::super::versions::record_file(&p, "gtm", "edit_tool", None);
        let (c, t0) = (db(), Instant::now());
        let mut t = Tracker::new(&p, "by hand\nby the worker\nlater, unseen\n");
        say(&mut t, &who("owner", "room"), "by the worker", "by the owner", t0);
        say(&mut t, &who("owner", "room"), "later", "sooner", t0);
        keep(&c, &mut t, t0, true);
        let got = corrections(&c, 0, None, 10).unwrap();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!((got[0].worker.as_str(), got[0].worker_proven_by.as_str(), got[0].before.as_str()),
            ("worker:gtm", "file_version:edit_tool", "by the worker"));
    }

    #[test]
    fn secrets_are_masked_and_a_credential_files_content_is_never_kept() {
        let (c, t0) = (db(), Instant::now());
        let owner = who("owner", "room");
        let mut t = Tracker::new(Path::new("/w/a.md"), "x\n");
        t.change(&[(0, 0, "OPENAI_API_KEY=sk-proj-abcdefghijklmnop1234\n".into())], &owner, t0);
        keep(&c, &mut t, t0, true);
        let mut t = Tracker::new(Path::new("/w/prod.env"), "A=1\n");
        t.change(&[(0, 0, "PLAIN=hunter2\n".into())], &owner, t0);
        keep(&c, &mut t, t0, true);
        // Not a key, and not spelled like one here: the commit hook's scan reads this file.
        let edge = |w: &str| format!("-----{w} RSA {} KEY-----", "PRIVATE");
        let key = format!("{}\nAAAA\nBBBB\n{}\nafter\n", edge("BEGIN"), edge("END"));
        let mut t = Tracker::new(Path::new("/w/k.md"), &key);
        say(&mut t, &owner, "BBBB", "CCCC", t0);
        say(&mut t, &owner, "after", "later", t0);
        keep(&c, &mut t, t0, true);
        let all: String = c.prepare("SELECT before_text, after_text, prev_authors FROM doc_edits").unwrap()
            .query_map([], |r| Ok(format!("{:?}{:?}{}", r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?)))
            .unwrap().map(Result::unwrap).collect();
        for secret in ["abcdefghijklmnop1234", "hunter2", "BBBB", "CCCC"] {
            assert!(!all.contains(secret), "{secret} was kept: {all}");
        }
        assert!(all.contains("later"), "text after the key block is kept: {all}");
        let (rows, n) = list(&c, Some("/w/prod.env"), None, i64::MAX, 10).unwrap();
        assert_eq!((n, rows[0]["withheld"].as_str()), (1, Some("credential file: hash only")), "that it changed is still on record");
    }

    #[test]
    fn an_apps_operation_is_kept_as_it_came_beside_the_text_edits() {
        let c = db();
        let op = |path: &str, op: Value| Op { path: path.into(), who: who("owner", "room"), doc_kind: "sheet".into(), op };
        insert_op(&c, &op("/w/b.xlsx", json!({"set": {"B2": "=A1*2"}, "note": "OPENAI_API_KEY=sk-proj-abcdefghijklmnop1234"}))).unwrap();
        insert_op(&c, &op("/w/b.xlsx", json!({"paste": "x".repeat(MAX_SIDE_BYTES)}))).unwrap();
        let (rows, _) = list(&c, Some("/w/b.xlsx"), None, i64::MAX, 10).unwrap();
        assert_eq!((rows[1]["doc_kind"].as_str(), rows[1]["kind"].as_str(), rows[1]["op"]["set"]["B2"].as_str()), (Some("sheet"), Some("op"), Some("=A1*2")));
        assert!(!rows[1].to_string().contains("abcdefghijklmnop1234"));
        assert!(rows[0]["op"].is_null() && rows[0]["truncated"] == true, "too large to keep, and says so");
        assert!(corrections(&c, 0, None, 10).unwrap().is_empty(), "amux does not guess whose cell it was");
        assert!(valid_doc_kind("sheet") && !valid_doc_kind("text") && !valid_doc_kind("A b"));
    }

    #[test]
    fn the_record_is_append_only() {
        let (c, t0) = (db(), Instant::now());
        let mut t = Tracker::new(Path::new("/w/a.md"), "");
        t.change(&[(0, 0, "x\n".into())], &who("owner", "room"), t0);
        keep(&c, &mut t, t0, true);
        assert!(c.execute("UPDATE doc_edits SET actor='worker:x'", []).is_err());
    }

    #[test]
    fn a_hook_names_the_change_found_on_disk_and_only_that_one() {
        let (c, t0) = (db(), Instant::now());
        let mut t = Tracker::new(Path::new("/w/a.md"), "a\n");
        let hook = Who { proven_by: "worker_hook:edit_tool".into(), ..who("worker:gtm", "disk") };
        assert!(!t.name_disk_change(&hook, t0), "nothing found on disk yet");
        t.change(&[(2, 0, "typed\n".into())], &who("owner", "room"), t0);
        t.change(&[(2, 0, "on disk\n".into())], &who(UNATTRIBUTED, "disk"), t0);
        assert!(t.name_disk_change(&hook, t0));
        assert!(!t.name_disk_change(&hook, t0), "named once");
        say(&mut t, &who("owner", "room"), "on disk", "corrected", t0);
        keep(&c, &mut t, t0, true);
        let got = corrections(&c, 0, None, 10).unwrap();
        assert_eq!((got.len(), got[0].worker_proven_by.as_str()), (1, "worker_hook:edit_tool"), "{got:?}");
    }
}
