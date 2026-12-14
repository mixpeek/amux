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
//! - any other room gets a doc the first time someone sends a Yjs update in
//!   it, held in memory only.
//!
//! Offsets are UTF-16, as in the browser's Yjs, so a text index means the same
//! thing on both sides.

use base64::Engine as _;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime};
use yrs::updates::decoder::Decode;
use yrs::{Doc, GetString, OffsetKind, Options, ReadTxn, StateVector, Text, Transact, Update};

/// The shared text of a markdown file room.
pub(crate) const MD_TEXT: &str = "content";
/// How long a doc waits after its last change before it is saved.
pub(crate) const SAVE_DEBOUNCE_MS: u128 = 700;
/// The largest markdown file a room will mirror (bigger stays a plain file).
const MAX_MD_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Backing {
    /// `doc:<name>`, saved at this path.
    Doc(PathBuf),
    /// `file:<path>.md`: the doc's text is the file.
    Markdown(PathBuf),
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
}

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
    let path = room.strip_prefix("file:")?;
    let lower = path.to_ascii_lowercase();
    (lower.ends_with(".md") || lower.ends_with(".markdown")).then(|| Backing::Markdown(PathBuf::from(path)))
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

impl YRoom {
    /// Open a room's doc from its backing: the saved state, the file's text,
    /// or nothing.
    pub(crate) fn open(backing: Backing) -> Self {
        let doc = new_doc();
        let mut room = YRoom { doc, backing, dirty: None, disk_mtime: None, disk_text: String::new() };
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
                room.disk_text = text;
                room.disk_mtime = mtime(&path);
            }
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

    /// Replace a text with `new` by its smallest middle edit (common prefix
    /// and suffix kept), so concurrent edits elsewhere in it survive. Returns
    /// the update this produced, for relaying.
    pub(crate) fn set_text(&mut self, name: &str, new: &str) -> Option<Vec<u8>> {
        let old = self.text(name);
        if old == new {
            return None;
        }
        let o: Vec<u16> = old.encode_utf16().collect();
        let n: Vec<u16> = new.encode_utf16().collect();
        let mut pre = 0;
        while pre < o.len() && pre < n.len() && o[pre] == n[pre] {
            pre += 1;
        }
        let mut suf = 0;
        while suf < o.len() - pre && suf < n.len() - pre && o[o.len() - 1 - suf] == n[n.len() - 1 - suf] {
            suf += 1;
        }
        // Never split a surrogate pair at either edge, in either text. (An
        // index at the very end has no unit to check: appended text.)
        let low = |v: &[u16], i: usize| i < v.len() && (0xDC00..0xE000).contains(&v[i]);
        let high = |v: &[u16], s: usize| v.len() > s && (0xD800..0xDC00).contains(&v[v.len() - s - 1]);
        while pre > 0 && (low(&o, pre) || low(&n, pre)) {
            pre -= 1;
        }
        while suf > 0 && (high(&o, suf) || high(&n, suf)) {
            suf -= 1;
        }
        let before = self.doc.transact().state_vector();
        let t = self.doc.get_or_insert_text(name);
        {
            let mut txn = self.doc.transact_mut();
            let del = (o.len() - pre - suf) as u32;
            if del > 0 {
                t.remove_range(&mut txn, pre as u32, del);
            }
            let ins = String::from_utf16_lossy(&n[pre..n.len() - suf]);
            if !ins.is_empty() {
                t.insert(&mut txn, pre as u32, &ins);
            }
        }
        self.dirty = Some(Instant::now());
        Some(self.doc.transact().encode_state_as_update_v1(&before))
    }
}

/// What a save pass did to one room.
#[derive(Debug, PartialEq)]
pub(crate) enum Saved {
    Nothing,
    Wrote,
    /// The file changed on disk; this update brings the doc to it.
    ReadBack(Vec<u8>),
    Failed(String),
}

/// Save a room if its debounce has passed, and for a markdown file pick up a
/// change made on disk by something else.
pub(crate) fn save_room(r: &mut YRoom, now: Instant, force: bool) -> Saved {
    let due = r.dirty.is_some_and(|t| force || now.duration_since(t).as_millis() >= SAVE_DEBOUNCE_MS);
    match r.backing.clone() {
        Backing::Memory => Saved::Nothing,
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
            if on_disk.is_some() && on_disk != r.disk_mtime {
                // Someone else wrote the file. Their text wins for the parts it
                // changed: diff disk-before to disk-now onto the doc, so live
                // edits elsewhere are kept.
                let now_text = std::fs::read_to_string(&path).unwrap_or_default();
                r.disk_mtime = on_disk;
                if now_text != r.disk_text {
                    let merged = three_way(&r.disk_text, &now_text, &r.text(MD_TEXT));
                    r.disk_text = now_text;
                    let upd = r.set_text(MD_TEXT, &merged);
                    if r.text(MD_TEXT) == r.disk_text {
                        r.dirty = None;
                    }
                    return upd.map(Saved::ReadBack).unwrap_or(Saved::Nothing);
                }
            }
            if !due {
                return Saved::Nothing;
            }
            let text = r.text(MD_TEXT);
            if text == r.disk_text {
                r.dirty = None;
                return Saved::Nothing;
            }
            match write_atomic(&path, text.as_bytes()) {
                Ok(()) => {
                    r.disk_text = text;
                    r.disk_mtime = mtime(&path);
                    r.dirty = None;
                    Saved::Wrote
                }
                Err(e) => Saved::Failed(e),
            }
        }
    }
}

/// Apply the change from `base` to `theirs` onto `ours`, when it is one
/// contiguous edit (what an editor's save usually is); otherwise take theirs.
fn three_way(base: &str, theirs: &str, ours: &str) -> String {
    if ours == base {
        return theirs.to_string();
    }
    let (b, t): (Vec<char>, Vec<char>) = (base.chars().collect(), theirs.chars().collect());
    let mut pre = 0;
    while pre < b.len() && pre < t.len() && b[pre] == t[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < b.len() - pre && suf < t.len() - pre && b[b.len() - 1 - suf] == t[t.len() - 1 - suf] {
        suf += 1;
    }
    let removed: String = b[pre..b.len() - suf].iter().collect();
    let added: String = t[pre..t.len() - suf].iter().collect();
    let head: String = b[..pre].iter().collect();
    // Place the edit by its context in OUR text, when that context is unique.
    if let Some(at) = ours.find(&format!("{head}{removed}")).filter(|_| ours.matches(&format!("{head}{removed}")).count() == 1) {
        let start = at + head.len();
        let mut out = String::with_capacity(ours.len() + added.len());
        out.push_str(&ours[..start]);
        out.push_str(&added);
        out.push_str(&ours[start + removed.len()..]);
        return out;
    }
    theirs.to_string()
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
    fn set_text_makes_the_smallest_edit_and_bad_updates_are_refused() {
        let mut r = YRoom::open(Backing::Memory);
        r.set_text(MD_TEXT, "abc 😀 def");
        r.set_text(MD_TEXT, "abc 😀 xyz def");
        assert_eq!(r.text(MD_TEXT), "abc 😀 xyz def");
        assert!(r.set_text(MD_TEXT, "abc 😀 xyz def").is_none());
        r.set_text(MD_TEXT, "abc 😀 xyz def and more");   // appended: the edge is the end
        r.set_text(MD_TEXT, "start abc 😀 xyz def and more");   // prepended
        r.set_text(MD_TEXT, "😀");
        r.set_text(MD_TEXT, "😀😀");
        assert_eq!(r.text(MD_TEXT), "😀😀");
        assert!(r.apply(b"\xff\x00garbage").is_err());
        assert_eq!(three_way("a\nb\n", "a\nB\n", "x\na\nb\n"), "x\na\nB\n");
    }
}
