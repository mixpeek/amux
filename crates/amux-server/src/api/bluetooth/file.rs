//! The Bluetooth stream as a file: `<AMUX_HOME>/bluetooth/live.jsonl` (owner,
//! 2026-12-17: "Ideally the stream just goes into a file and amux reads it in
//! real time").
//!
//! One JSON object per line, one line per reading, every device in the one
//! file, appended before the same bytes go to the live subscribers. A reader
//! follows it with `tail -F` (capital F: the file is replaced when it fills).
//!
//! IT IS A FEED, NOT A RECORDING. At [`LIMIT`] bytes the file becomes
//! `live.jsonl.1`, replacing the one before, and a new one starts, so the two
//! never pass twice the limit and nothing lists, names or exports them.
//!
//! NOTHING IS HELD OPEN. Each batch opens the file, checks it and appends in one
//! write, so a restart, a rotation or somebody deleting the file needs no
//! recovery step of its own. A server killed in the middle of an append can
//! leave a last line with no end; the next append blanks it out in place (the
//! length stays the same, so a reader following the file keeps its position).

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Size at which the file is replaced. A heart-rate strap fills it in about
/// twelve hours; a 100 Hz sensor in about eight minutes.
pub(crate) const LIMIT: u64 = 16 << 20;
/// A line is at most this long, so this much tail always holds a torn one's start.
const TAIL: u64 = 64 << 10;

pub(crate) fn path() -> PathBuf {
    crate::config::amux_home().join("bluetooth").join("live.jsonl")
}

pub(crate) fn previous(path: &Path) -> PathBuf {
    path.with_extension("jsonl.1")
}

/// Room left on the disk for everything else. A disk that fills in the middle of
/// a write takes part of a batch, and a reader following the file sees that half
/// line even though it is taken back at once (2026-12-17, on a 4 MB volume).
const KEEP_FREE: u64 = 64 << 20;

/// Refuse a write that would leave less than [`KEEP_FREE`]. An unreadable free
/// space (None) is no reason to refuse: the write itself will say.
fn room(free: Option<u64>, need: u64) -> std::io::Result<()> {
    match free {
        Some(f) if f < KEEP_FREE + need => Err(std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            format!("the disk is nearly full ({} MB free)", f >> 20),
        )),
        _ => Ok(()),
    }
}

fn open(path: &Path) -> std::io::Result<std::fs::File> {
    let mut o = OpenOptions::new();
    o.read(true).append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)
}

/// Make the (empty) file, so a reader can attach before the first reading.
pub(crate) fn ensure(path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    open(path).map(drop)
}

/// Blank out a last line that never got its end. Returns how many bytes it was.
fn repair(path: &Path, file: &mut std::fs::File, len: u64) -> std::io::Result<u64> {
    if len == 0 {
        return Ok(0);
    }
    let from = len.saturating_sub(TAIL);
    file.seek(SeekFrom::Start(from))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    if tail.last() == Some(&b'\n') {
        return Ok(0);
    }
    let start = tail.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let torn = tail.len() - start;
    let mut blank = vec![b' '; torn];
    blank[torn - 1] = b'\n';
    // Not the append handle: that one writes at the end wherever it is put.
    let mut w = OpenOptions::new().write(true).open(path)?;
    w.seek(SeekFrom::Start(from + start as u64))?;
    w.write_all(&blank)?;
    Ok(torn as u64)
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Appended {
    /// Bytes of an unfinished last line that were blanked first.
    pub repaired: u64,
    pub rotated: bool,
}

/// Append whole lines (each already ends in a newline). Call it from one place
/// at a time: [`super::relay`] holds the lock that keeps the file and the live
/// stream in the same order.
pub(crate) fn append(path: &Path, lines: &[u8], limit: u64) -> std::io::Result<Appended> {
    ensure(path)?;
    let mut out = Appended::default();
    let mut file = open(path)?;
    let mut len = file.metadata()?.len();
    let free = path.parent().and_then(crate::api::health::statvfs_exact).map(|(gb, _)| (gb * 1_073_741_824.0) as u64);
    room(free, lines.len() as u64)?;
    out.repaired = repair(path, &mut file, len)?;
    if len > 0 && len + lines.len() as u64 > limit {
        std::fs::rename(path, previous(path))?;
        file = open(path)?;
        len = 0;
        out.rotated = true;
    }
    if let Err(e) = file.write_all(lines) {
        // The disk can still fill under the check above. Put the file back as it was, so
        // no half line is left for a reader; if even that fails, the next
        // append blanks it.
        if let Err(undo) = file.set_len(len) {
            tracing::warn!(target: "amux::bluetooth", error = %undo, verdict = "bluetooth_file_torn",
                "a half-written Bluetooth reading could not be taken back; the next append blanks it");
        }
        return Err(e);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(p: &Path) -> Vec<String> {
        std::fs::read_to_string(p).unwrap().lines().map(String::from).collect()
    }

    #[test]
    fn a_reader_can_attach_before_the_first_reading() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("bluetooth/live.jsonl");
        ensure(&p).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 0);
        append(&p, b"{\"a\":1}\n", LIMIT).unwrap();
        ensure(&p).unwrap();
        assert_eq!(lines(&p), ["{\"a\":1}"], "a restart keeps what is there");
    }

    #[test]
    fn an_unfinished_last_line_is_blanked_in_place() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("live.jsonl");
        std::fs::write(&p, "{\"a\":1}\n{\"a\":2,\"he").unwrap();
        let was = std::fs::metadata(&p).unwrap().len();
        let got = append(&p, b"{\"a\":3}\n", LIMIT).unwrap();
        assert_eq!(got, Appended { repaired: 10, rotated: false });
        assert_eq!(std::fs::metadata(&p).unwrap().len(), was + 8, "a follower's position still holds");
        let l = lines(&p);
        assert_eq!((l[0].as_str(), l[1].trim(), l[2].as_str()), ("{\"a\":1}", "", "{\"a\":3}"));
        // The whole file is one unfinished line.
        std::fs::write(&p, "{\"a").unwrap();
        append(&p, b"{\"a\":4}\n", LIMIT).unwrap();
        assert_eq!(lines(&p).last().unwrap(), "{\"a\":4}");
        assert_eq!(append(&p, b"{\"a\":5}\n", LIMIT).unwrap().repaired, 0);
    }

    #[test]
    fn a_nearly_full_disk_is_refused_before_anything_is_written() {
        assert!(room(Some(KEEP_FREE + 99), 100).unwrap_err().to_string().contains("64 MB free"));
        assert!(room(Some(KEEP_FREE + 100), 100).is_ok());
        assert!(room(None, 100).is_ok(), "unknown free space is not a full disk");
    }

    #[test]
    fn a_full_file_becomes_the_previous_one_and_only_one_is_kept() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("live.jsonl");
        let mut rotations = 0;
        for i in 0..10 {
            let r = append(&p, format!("{{\"n\":{i}}}\n").as_bytes(), 24).unwrap();
            rotations += usize::from(r.rotated);
        }
        assert_eq!(rotations, 3);
        assert_eq!(lines(&previous(&p)), ["{\"n\":6}", "{\"n\":7}", "{\"n\":8}"]);
        assert_eq!(lines(&p), ["{\"n\":9}"]);
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 2);
        // A batch larger than the limit still goes in whole.
        append(&p, "x\n".repeat(40).as_bytes(), 24).unwrap();
        assert_eq!(lines(&p).len(), 40);
    }
}
