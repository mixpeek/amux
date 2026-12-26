//! How often a conversation was compacted, read from its transcript once.
//!
//! Transcripts are append-only and reach 648 MB, so the scan keeps its place per file and
//! reads only what was appended since. Until 2026-12-26 that place lived in memory only: the
//! context-health job runs right after every start, and each restart read every worker's
//! transcript again from the first byte, 254 of them. The places are now saved in
//! `<home>/compact-scans.json`, at most [`SAVE_AFTER`] bytes of reading behind.
//!
//! Only the server turns the file on ([`persist_at`]); a test or a tool scans in memory.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The one marker that means "the conversation was compacted here".
///
/// A single compaction writes SEVERAL records: a `system` row with
/// `subtype:"compact_boundary"` (carrying `compactMetadata`), and a separate
/// row flagged `isCompactSummary`. The first draft of the census behind
/// AMUX-3742 counted any of the three and reported exactly 2x the truth —
/// median 17 where the answer was 8. Count boundaries, not their debris.
const COMPACT_BOUNDARY_MARKER: &[u8] = b"\"subtype\":\"compact_boundary\"";
/// The read size: a memory bound per iteration, never a scan bound.
const CHUNK: u64 = 64 * 1024 * 1024;
/// What a restart in the middle of a pass may have to read again; each pass ends with a save.
const SAVE_AFTER: u64 = 256 * 1024 * 1024;
/// Raise it when a saved place no longer means what it did; the old file is then ignored.
const VERSION: u32 = 1;

/// What the incremental boundary scan knows about one transcript.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompactScan {
    pub count: u32,
    /// `compactMetadata.preTokens` of the second-newest and newest boundary:
    /// the context size each compaction fired at (gs12 review finding 12).
    pub pre_tokens_prev: Option<u64>,
    pub pre_tokens_last: Option<u64>,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct Place {
    /// A replaced file is another file, whatever its length.
    inode: u64,
    offset: u64,
    scan: CompactScan,
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    version: u32,
    places: HashMap<PathBuf, Place>,
}

#[derive(Default)]
struct Scans {
    places: HashMap<PathBuf, Place>,
    file: Option<PathBuf>,
    unsaved: u64,
    read: u64,
}

impl Scans {
    fn open(file: PathBuf) -> Self {
        let places = std::fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice::<Saved>(&b).ok())
            .filter(|s| s.version == VERSION)
            .map(|s| s.places)
            .unwrap_or_default();
        Scans { places, file: Some(file), ..Default::default() }
    }

    fn save(&mut self) {
        let Some(file) = &self.file else { return };
        self.unsaved = 0;
        self.places.retain(|p, _| p.exists());
        let tmp = file.with_extension("json.tmp");
        let saved = serde_json::to_vec(&Saved { version: VERSION, places: self.places.clone() })
            .map_err(std::io::Error::other)
            .and_then(|b| std::fs::write(&tmp, b))
            .and_then(|()| std::fs::rename(&tmp, file));
        if let Err(error) = saved {
            tracing::warn!(%error, measured = true, n_considered = self.places.len(), verdict = "compact_scans_not_saved",
                "the transcript scan's places could not be saved; the next restart reads the transcripts again");
        }
    }

    fn scan(&mut self, path: &Path, chunk: u64) -> Option<CompactScan> {
        let meta = std::fs::metadata(path).ok()?;
        let len = meta.len();
        let mut at = self.places.get(path).copied().unwrap_or_default();
        if at.inode != meta.ino() || at.offset > len {
            // New here, rotated or replaced: a count of a file that no longer exists is no answer.
            at = Place { inode: meta.ino(), ..Default::default() };
        }
        if len > at.offset {
            self.read_on(path, chunk.max(4096), len, &mut at)?;
            self.places.insert(path.to_path_buf(), at);
            if self.unsaved >= SAVE_AFTER {
                self.save();
            }
        }
        Some(at.scan)
    }

    /// To the end of the file, chunk by chunk. A single bounded read once returned the count of
    /// the first 64 MB of 324 as the answer (30 for 75). The offset only advances to the last
    /// complete line, so a record caught mid-write, or cut by a chunk, is read again whole.
    fn read_on(&mut self, path: &Path, chunk: u64, len: u64, at: &mut Place) -> Option<()> {
        let mut f = std::fs::File::open(path).ok()?;
        f.seek(SeekFrom::Start(at.offset)).ok()?;
        while len > at.offset {
            let mut buf = Vec::with_capacity((len - at.offset).min(chunk) as usize);
            (&f).take(chunk).read_to_end(&mut buf).ok()?;
            self.read += buf.len() as u64;
            // No complete line: leave the place where it is and stop rather than spin.
            let Some(end) = buf.iter().rposition(|b| *b == b'\n') else { break };
            for line in buf[..=end].split(|b| *b == b'\n') {
                fold(&mut at.scan, line);
            }
            at.offset += end as u64 + 1;
            self.unsaved += end as u64 + 1;
            if end + 1 < buf.len() {
                f.seek(SeekFrom::Start(at.offset)).ok()?;
            }
        }
        Some(())
    }
}

fn fold(scan: &mut CompactScan, line: &[u8]) {
    let hits = line.windows(COMPACT_BOUNDARY_MARKER.len()).filter(|w| *w == COMPACT_BOUNDARY_MARKER).count() as u32;
    if hits == 0 {
        return;
    }
    scan.count += hits;
    // A boundary whose metadata does not parse still counts; it just carries no size.
    let pre = serde_json::from_slice::<Value>(line)
        .ok()
        .and_then(|v| v.pointer("/compactMetadata/preTokens").and_then(Value::as_u64));
    if pre.is_some() {
        scan.pre_tokens_prev = scan.pre_tokens_last;
        scan.pre_tokens_last = pre;
    }
}

static SCANS: Mutex<Option<Scans>> = Mutex::new(None);

/// Take up the places saved in `file`, and keep them there from now on.
pub fn persist_at(file: PathBuf) {
    let scans = Scans::open(file);
    tracing::info!(measured = true, n_considered = scans.places.len(), verdict = "compact_scans_restored",
        "transcript scan places taken up from the last server");
    if let Ok(mut s) = SCANS.lock() {
        *s = Some(scans);
    }
}

/// Transcript bytes read since the last call, for the job's log line. Saves the places too.
pub fn end_pass() -> u64 {
    let Ok(mut s) = SCANS.lock() else { return 0 };
    let Some(s) = s.as_mut() else { return 0 };
    if s.unsaved > 0 {
        s.save();
    }
    std::mem::take(&mut s.read)
}

/// The incremental counter behind a worker's generations.
pub fn count_compact_boundaries(path: &Path) -> Option<u32> {
    count_compact_boundaries_with_chunk(path, CHUNK)
}

/// [`count_compact_boundaries`] with the read size exposed, so a test can prove the scan
/// reaches the end of a file larger than one chunk without writing 64 MB.
pub fn count_compact_boundaries_with_chunk(path: &Path, chunk: u64) -> Option<u32> {
    scan(path, chunk).map(|s| s.count)
}

/// The context size the last two compactions fired at, from the same scan.
pub fn compact_pre_tokens(path: &Path) -> Option<CompactScan> {
    scan(path, CHUNK)
}

fn scan(path: &Path, chunk: u64) -> Option<CompactScan> {
    SCANS.lock().ok()?.get_or_insert_with(Scans::default).scan(path, chunk)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn boundary(pre: u64) -> String {
        format!("{{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"compactMetadata\":{{\"preTokens\":{pre}}}}}\n")
    }

    fn append(p: &Path, s: &str) {
        std::fs::OpenOptions::new().create(true).append(true).open(p).unwrap().write_all(s.as_bytes()).unwrap();
    }

    /// Each `Scans::open` is a restart.
    #[test]
    fn a_restart_reads_only_what_was_appended() {
        let d = tempfile::tempdir().unwrap();
        let (t, file) = (d.path().join("c.jsonl"), d.path().join("places.json"));
        let filler = "{\"type\":\"user\"}\n".repeat(2000);
        append(&t, &(boundary(900) + &filler + &boundary(800)));
        let mut first = Scans::open(file.clone());
        assert_eq!(first.scan(&t, 4096).unwrap().count, 2);
        assert!(first.read >= std::fs::metadata(&t).unwrap().len());
        first.save();

        let mut second = Scans::open(file.clone());
        assert_eq!(second.scan(&t, CHUNK).unwrap().count, 2);
        assert_eq!(second.read, 0, "a restart read a transcript that had not changed");
        append(&t, &boundary(300));
        let got = second.scan(&t, CHUNK).unwrap();
        assert_eq!((got.count, got.pre_tokens_prev, got.pre_tokens_last), (3, Some(800), Some(300)));
        assert_eq!(second.read, boundary(300).len() as u64);
    }

    #[test]
    fn a_replaced_transcript_is_read_from_the_start() {
        let d = tempfile::tempdir().unwrap();
        let (t, file) = (d.path().join("c.jsonl"), d.path().join("places.json"));
        append(&t, &(boundary(900) + &boundary(800)));
        let mut first = Scans::open(file.clone());
        first.scan(&t, CHUNK).unwrap();
        first.save();
        // Longer than the old one, so only its identity tells.
        let other = d.path().join("other");
        append(&other, &(boundary(700) + &"{\"type\":\"user\"}\n".repeat(50)));
        std::fs::rename(&other, &t).unwrap();
        assert_eq!(Scans::open(file).scan(&t, CHUNK).unwrap().count, 1);
    }

    #[test]
    fn a_file_that_cannot_be_used_is_a_fresh_start_and_gone_transcripts_leave_it() {
        let d = tempfile::tempdir().unwrap();
        let (t, file) = (d.path().join("c.jsonl"), d.path().join("places.json"));
        append(&t, &boundary(900));
        for bad in ["not json", "{\"version\":0,\"places\":{}}"] {
            std::fs::write(&file, bad).unwrap();
            assert_eq!(Scans::open(file.clone()).scan(&t, CHUNK).unwrap().count, 1);
        }
        let mut s = Scans::open(file.clone());
        s.scan(&t, CHUNK).unwrap();
        std::fs::remove_file(&t).unwrap();
        s.save();
        assert!(Scans::open(file).places.is_empty());
    }
}
