//! A terminal asleep: a stopped worker's screen and history in a file, and no process.
//!
//! amux keeps a stopped, paused or archived worker's terminal so it can be read
//! and so its next start carries on under the old text. In tmux that took a shell
//! and a log writer each, for as long as the worker slept. Here it writes
//! itself down and ends; reading it reads the file, and the next `new-session` of
//! that name starts with the text in place.
//!
//! No environment is kept: it can hold keys.
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Line { pub bytes: Vec<u8>, pub width: u16, pub wrapped: bool }

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Nap {
    pub name: String,
    pub cwd: String,
    pub rows: u16,
    pub cols: u16,
    pub created: u64,
    /// History, then the screen's own lines.
    pub lines: Vec<Line>,
    /// How many of `lines` are history.
    pub history: usize,
}

const MARK: &[u8] = b"rmux1\n";

pub fn path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.nap", crate::stem(name)))
}

impl Nap {
    pub fn save(&self, dir: &Path) -> Result<()> {
        let mut b = MARK.to_vec();
        for s in [&self.name, &self.cwd] { b.extend((s.len() as u32).to_le_bytes()); b.extend(s.as_bytes()); }
        b.extend(self.rows.to_le_bytes());
        b.extend(self.cols.to_le_bytes());
        b.extend(self.created.to_le_bytes());
        b.extend((self.history as u32).to_le_bytes());
        b.extend((self.lines.len() as u32).to_le_bytes());
        for l in &self.lines {
            b.extend((l.bytes.len() as u32).to_le_bytes());
            b.extend(l.width.to_le_bytes());
            b.push(l.wrapped as u8);
            b.extend(&l.bytes);
        }
        // Whole or not at all: the terminal ends as soon as this returns.
        let (to, tmp) = (path(dir, &self.name), dir.join(format!("{}.nap.{}", crate::stem(&self.name), std::process::id())));
        std::fs::write(&tmp, b)?;
        std::fs::File::open(&tmp)?.sync_all()?;
        std::fs::rename(tmp, to)
    }

    pub fn load(dir: &Path, name: &str) -> Result<Nap> {
        let b = std::fs::read(path(dir, name))?;
        let mut r = Reader(b.strip_prefix(MARK).ok_or_else(bad)?);
        let text = |r: &mut Reader| -> Result<String> { let n = r.u32()? as usize; String::from_utf8(r.take(n)?.to_vec()).map_err(|_| bad()) };
        let mut n = Nap { name: text(&mut r)?, cwd: text(&mut r)?, rows: r.u16()?, cols: r.u16()?, created: r.u64()?, history: r.u32()? as usize, lines: vec![] };
        for _ in 0..r.u32()? {
            let len = r.u32()? as usize;
            n.lines.push(Line { width: r.u16()?, wrapped: r.take(1)?[0] == 1, bytes: r.take(len)?.to_vec() });
        }
        if n.name != name || n.history > n.lines.len() { return Err(bad()) }
        Ok(n)
    }
}

fn bad() -> Error { Error::new(ErrorKind::InvalidData, "a damaged nap file") }

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.0.len() < n { return Err(bad()) }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u16(&mut self) -> Result<u16> { Ok(u16::from_le_bytes(self.take(2)?.try_into().map_err(|_| bad())?)) }
    fn u32(&mut self) -> Result<u32> { Ok(u32::from_le_bytes(self.take(4)?.try_into().map_err(|_| bad())?)) }
    fn u64(&mut self) -> Result<u64> { Ok(u64::from_le_bytes(self.take(8)?.try_into().map_err(|_| bad())?)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn what_is_saved_is_what_is_read_and_a_cut_file_is_an_error() {
        let d = std::env::temp_dir().join(format!("rmux-nap-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let n = Nap { name: "amux-w".into(), cwd: "/tmp".into(), rows: 5, cols: 80, created: 7, history: 1,
            lines: vec![Line { bytes: b"\x1b[31mold\x1b[0m".to_vec(), width: 3, wrapped: false }, Line { bytes: vec![0xe6, 0xbc, 0xa2], width: 80, wrapped: true }] };
        n.save(&d).unwrap();
        assert_eq!(Nap::load(&d, "amux-w").unwrap(), n);
        let p = path(&d, "amux-w");
        let b = std::fs::read(&p).unwrap();
        for cut in [0, 5, 20, b.len() - 1] { std::fs::write(&p, &b[..cut]).unwrap(); assert!(Nap::load(&d, "amux-w").is_err(), "{cut}"); }
        std::fs::remove_dir_all(&d).unwrap();
    }
}
