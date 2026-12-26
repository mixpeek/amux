//! The worker's readable log. The rules are those of the Python writer tmux's
//! `pipe-pane` ran, one process per worker: `tests/log_parity.rs` holds the two
//! to the same bytes on a recorded Claude session.
use regex::bytes::{Captures, Regex};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub struct Log {
    path: PathBuf,
    file: File,
    max: u64,
    raw: bool,
    flush: Duration,
    buf: Vec<u8>,
    prev: Option<Vec<u8>>,
    last: Instant,
    held: Option<Instant>,
    csi: Regex,
    other: Regex,
    pad: Regex,
}

/// A partial line longer than this is written as it is.
const HARD: usize = 1 << 20;

impl Log {
    pub fn open(path: PathBuf, max: u64, raw: bool, flush: Duration) -> std::io::Result<Log> {
        let re = |s: &str| Regex::new(s).map_err(std::io::Error::other);
        Ok(Log {
            file: OpenOptions::new().create(true).append(true).open(&path)?,
            path, max, raw, flush, buf: vec![], prev: None, last: Instant::now(), held: None,
            csi: re(r"(?-u)\x1b\[[0-9;?]*([a-zA-Z])")?,
            other: re(r"(?-u)\x1b\]8;[^\x1b]*\x1b\\|\x1b\][^\x07]*\x07|\x1b\][^\x1b]*\x1b\\|\x1b[()][A-Z0-9]|\x1b[\x20-\x2f]*[\x40-\x7e]")?,
            pad: re(r"(?-u)([^ \t\n\r\x0b\x0c])[ \t]{2,}")?,
        })
    }

    /// What another program needs to go on with this log in the middle of a line.
    pub fn part(&self) -> crate::handover::LogPart {
        crate::handover::LogPart { path: self.path.to_string_lossy().into_owned(), max: self.max, raw: self.raw, flush_ms: self.flush.as_millis() as u64, buf: self.buf.clone(), prev: self.prev.clone() }
    }

    pub fn again(p: &crate::handover::LogPart) -> std::io::Result<Log> {
        let mut l = Log::open(p.path.clone().into(), p.max, p.raw, Duration::from_millis(p.flush_ms))?;
        (l.buf, l.prev) = (p.buf.clone(), p.prev.clone());
        Ok(l)
    }

    pub fn feed(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if self.raw {
            self.file.write_all(bytes)?;
            return self.roll();
        }
        self.buf.extend(bytes);
        self.last = Instant::now();
        self.lines(false)?;
        self.settle(false)
    }

    /// Whether text waits here for the rest of its line.
    pub fn waiting(&self) -> bool {
        !self.buf.is_empty()
    }

    /// Time passed with nothing new: write what has waited long enough.
    pub fn tick(&mut self) -> std::io::Result<()> {
        self.settle(false)
    }

    pub fn finish(&mut self) -> std::io::Result<()> {
        self.lines(true)?;
        self.settle(true)
    }

    fn lines(&mut self, eof: bool) -> std::io::Result<()> {
        loop {
            let j = self.buf.iter().position(|b| *b == b'\n');
            let k = self.buf.iter().position(|b| *b == b'\r');
            let (at, skip, redraw) = match (j, k) {
                (None, None) => return Ok(()),
                (j, Some(k)) if j.is_none_or(|j| k < j) => {
                    if k == self.buf.len() - 1 && !eof { return Ok(()) } // half of a "\r\n", perhaps
                    if self.buf.get(k + 1) == Some(&b'\n') { (k, 2, false) } else { (k, 1, true) }
                }
                (Some(j), _) => (j, 1, false),
                (None, Some(_)) => return Ok(()),
            };
            let seg: Vec<u8> = self.buf.drain(..at + skip).take(at).collect();
            self.emit(&seg, redraw)?;
            self.held = None;
        }
    }

    fn settle(&mut self, eof: bool) -> std::io::Result<()> {
        if self.buf.is_empty() {
            self.held = None;
            return Ok(());
        }
        let held = *self.held.get_or_insert_with(Instant::now);
        if self.buf.len() > HARD || eof || self.last.elapsed() >= self.flush {
            let b = std::mem::take(&mut self.buf);
            self.held = None;
            self.emit(&b, true)
        } else if held.elapsed() >= self.flush * 4 {
            if let Some(i) = self.buf.iter().rposition(|b| matches!(b, b' ' | b'\t')) {
                let b: Vec<u8> = self.buf.drain(..=i).collect();
                self.held = Some(Instant::now());
                return self.emit(&b, true);
            }
            Ok(())
        } else { Ok(()) }
    }

    fn emit(&mut self, seg: &[u8], redraw: bool) -> std::io::Result<()> {
        let s = self.csi.replace_all(seg, |c: &Captures| match c[1][0] {
            b'G' | b'C' | b'H' | b'f' | b'd' => b" ".to_vec(),
            b'A' | b'B' | b'E' | b'F' => b"\n".to_vec(),
            _ => vec![],
        });
        let s = self.other.replace_all(&s, &b""[..]);
        let s: Vec<u8> = s.iter().copied().filter(|b| !matches!(b, 0..=8 | 0x0b | 0x0c | 0x0e..=0x1f | 0x7f)).collect();
        let s = self.pad.replace_all(&s, &b"$1 "[..]);
        let parts: Vec<&[u8]> = s.split(|b| *b == b'\n').collect();
        for (i, p) in parts.iter().enumerate() {
            let p = p.trim_ascii_end();
            if p.is_empty() || ((redraw || i < parts.len() - 1) && self.prev.as_deref() == Some(p)) { continue }
            self.prev = Some(p.to_vec());
            self.file.write_all(&[p, b"\n"].concat())?;
            self.roll()?;
        }
        Ok(())
    }

    fn roll(&mut self) -> std::io::Result<()> {
        let n = self.file.metadata()?.len();
        if self.max == 0 || n < self.max { return Ok(()) }
        let mut old = self.path.clone().into_os_string();
        old.push(".1");
        std::fs::rename(&self.path, old)?;
        self.file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        writeln!(self.file, "=== amux log rotated {} ({n} bytes rolled to .1) ===", local_time())
    }
}

pub(crate) fn local_time() -> String {
    // SAFETY: localtime_r and strftime write only the buffers given.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        let mut b = [0u8; 32];
        let n = libc::strftime(b.as_mut_ptr().cast(), b.len(), c"%Y-%m-%dT%H:%M:%S".as_ptr(), &tm);
        String::from_utf8_lossy(&b[..n]).into_owned()
    }
}
