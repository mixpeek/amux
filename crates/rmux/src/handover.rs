//! A terminal's program replaced under it.
//!
//! A host keeps the program it began with, so without this a fix reaches a worker only
//! when the worker starts again. Here the host writes itself down, and becomes the new
//! program by `exec`: the same process, so the pty, the worker (its child), the launchd
//! job, the socket and `$TMUX_PANE` are all as they were. Nobody who is reading, typing or
//! waiting to connect is turned away.
//!
//! The new program first reads what was written, in a process of its own, and says so.
//! One that cannot, or that does not start, is never switched to.
use crate::host::{Asks, Spec};
use std::fs::File;
use std::io::{Error, Read, Result, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::path::Path;
use std::time::{Duration, Instant};
use vt100::state::{Reader, State};

/// Goes up when the layout does. A program that does not know it answers no.
const MARK: &[u8] = b"rmux-live-1\n";
/// How long the new program has to say it can read this terminal.
const PROOF: Duration = Duration::from_secs(20);

pub struct LogPart { pub path: String, pub max: u64, pub raw: bool, pub flush_ms: u64, pub buf: Vec<u8>, pub prev: Option<Vec<u8>> }
vt100::state!(LogPart { path, max, raw, flush_ms, buf, prev });

/// All of a terminal that is not in the kernel.
pub struct Live {
    pub dir: String, pub cwd: String, pub first_name: String, pub cols: u16, pub rows: u16, pub history: usize,
    pub base: Vec<(String, String)>, pub own: Vec<(String, String)>, pub argv: Vec<String>, pub umask: u16, pub job: Option<String>, pub fleet: bool,
    pub screen: vt100::Screen,
    /// The start of a sequence whose end has not come: fed again, it does what it would have.
    pub half: Vec<u8>,
    pub env: Vec<(String, String)>, pub child: i32, pub dead: Option<i32>, pub ended: u64, pub log: Option<LogPart>,
    pub version: u64, pub created: u64, pub activity: u64, pub name: String, pub window: String, pub remain: bool, pub manual: bool,
    pub master: i32, pub listener: i32, pub callers: Vec<i32>,
    /// Who asked for this, and is told once it is done.
    pub asker: i32,
}
vt100::state!(Live { dir, cwd, first_name, cols, rows, history, base, own, argv, umask, job, fleet, screen, half, env, child, dead, ended, log,
    version, created, activity, name, window, remain, manual, master, listener, callers, asker });

impl Live {
    pub fn spec(&self) -> Spec {
        Spec {
            name: self.first_name.clone(), dir: (&self.dir).into(), cwd: (&self.cwd).into(), cols: self.cols, rows: self.rows, history: self.history,
            base: self.base.clone(), env: self.own.clone(), argv: self.argv.clone(), remain: self.remain, umask: self.umask,
            job: self.job.clone(), said: Default::default(), fleet: self.fleet,
        }
    }

    pub fn parser(&self) -> vt100::Parser<Asks> {
        let (r, c) = self.screen.size();
        let mut p = vt100::Parser::new_with_callbacks(r, c, self.history, Asks::default());
        *p.screen_mut() = self.screen.clone();
        p.process(&self.half);
        p
    }

    /// Into a file that has no name: it holds the environment, and nothing is left of it
    /// when both programs have closed it.
    pub fn save(&self, dir: &Path) -> Result<File> {
        use std::os::unix::fs::OpenOptionsExt;
        let at = dir.join(format!(".live-{}", std::process::id()));
        crate::remove(&at);
        let mut f = std::fs::OpenOptions::new().create_new(true).read(true).write(true).mode(0o600).open(&at)?;
        crate::remove(&at);
        let mut b = MARK.to_vec();
        self.put(&mut b);
        f.write_all(&b)?;
        Ok(f)
    }

    pub fn load(fd: RawFd) -> Result<Live> {
        // SAFETY: the descriptor was given to this process to read, and is closed here.
        let mut f = unsafe { File::from_raw_fd(fd) };
        f.rewind()?;
        let mut b = vec![];
        f.read_to_end(&mut b)?;
        let no = |why: &str| Error::other(format!("this terminal cannot be taken over: {why}"));
        let mut r = Reader(b.strip_prefix(MARK).ok_or_else(|| no("another layout"))?);
        let l = Live::get(&mut r).ok_or_else(|| no("damaged"))?;
        if !r.0.is_empty() || !l.screen.sound() { return Err(no("damaged")) }
        Ok(l)
    }
}

pub fn keep(fd: RawFd, across_exec: bool) -> Result<()> {
    // SAFETY: sets one flag of an open descriptor.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, if across_exec { 0 } else { libc::FD_CLOEXEC }) } < 0 { return Err(Error::last_os_error()) }
    Ok(())
}

/// The new program reads the terminal in a process of its own. Nothing is switched yet.
pub fn proven(exe: &Path, f: &File) -> Result<()> {
    let fd = f.as_raw_fd();
    keep(fd, true)?;
    let child = std::process::Command::new(exe).args(["rmux-host", "--can-take", &fd.to_string()])
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn();
    keep(fd, false)?;
    let mut child = child?;
    let t = Instant::now();
    loop {
        if child.try_wait()?.is_some() { break }
        if t.elapsed() > PROOF { child.kill()?; child.wait()?; return Err(Error::other("the new program did not answer")) }
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut said = String::new();
    if let Some(mut o) = child.stdout.take() { o.read_to_string(&mut said)?; }
    if said.trim() == "yes" { Ok(()) } else { Err(Error::other("the new program cannot read this terminal")) }
}

/// Become `exe`. Returns only when the system refused, with everything as it was.
pub fn become_program(exe: &Path, live: &Live, f: &File) -> Error {
    use std::os::unix::process::CommandExt;
    let fds: Vec<RawFd> = [f.as_raw_fd(), live.master, live.listener, live.asker].into_iter().chain(live.callers.iter().copied()).filter(|d| *d >= 0).collect();
    let mut why = None;
    for d in &fds { if let Err(e) = keep(*d, true) { why = Some(e); } }
    let e = why.unwrap_or_else(|| std::process::Command::new(exe).args(["rmux-host", "--take", &f.as_raw_fd().to_string()]).exec());
    for d in fds { if let Err(e) = keep(d, false) { crate::say(&format!("verdict=descriptor_left_open fd={d} error={e}")); } }
    e
}

/// The end of `b` that is only the start of something: an escape sequence without its
/// last byte, or part of a character.
pub fn half(b: &[u8]) -> &[u8] {
    if let Some(i) = b.iter().rposition(|c| *c == 0x1b) {
        let s = &b[i + 1..];
        let whole = match s.first() {
            None => false,
            Some(b'[') => s[1..].iter().any(|c| (0x40..=0x7e).contains(c)),
            Some(b']') => s.contains(&7),
            // Ended by ESC \, which would have been the last ESC here.
            Some(b'P' | b'X' | b'^' | b'_') => false,
            Some(_) => s.iter().any(|c| (0x30..=0x7e).contains(c)),
        };
        if !whole { return &b[i..] }
    }
    let n = b.len();
    for k in 1..=3.min(n) {
        let c = b[n - k];
        if c & 0xc0 == 0x80 { continue }
        let need = match c { 0xc2..=0xdf => 2, 0xe0..=0xef => 3, 0xf0..=0xf4 => 4, _ => 1 };
        return if need > k { &b[n - k..] } else { &[] };
    }
    &[]
}

/// Which program this is: when it was built and its size. Every build differs, and the
/// server's copy keeps the time of the file it was copied from.
pub fn build(exe: &Path) -> Option<String> {
    let m = std::fs::metadata(exe).ok()?;
    let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    Some(format!("{t:x}-{:x}", m.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_is_what_has_no_end_yet() {
        for (b, want) in [
            (&b"plain"[..], &b""[..]), (b"a\x1b", b"\x1b"), (b"a\x1b[", b"\x1b["), (b"a\x1b[38;2;1", b"\x1b[38;2;1"), (b"a\x1b[1mb", b""),
            (b"\x1b]0;tit", b"\x1b]0;tit"), (b"\x1b]0;tit\x07x", b""), (b"\x1b]0;tit\x1b\\x", b""), (b"\x1b]0;tit\x1b", b"\x1b"),
            (b"\x1b(", b"\x1b("), (b"\x1b(B", b""), (b"\x1b7", b""), (b"ok\xe2\x94", b"\xe2\x94"), ("ok\u{2500}".as_bytes(), b""), (b"\xf0\x9f\x98", b"\xf0\x9f\x98"),
        ] { assert_eq!(half(b), want, "{b:?}"); }
    }

    /// The same bytes, cut anywhere and carried over there, leave the same screen.
    #[test]
    fn a_screen_carried_over_at_any_byte_ends_the_same() {
        let text = "one\r\n\x1b[31mred \u{6f22}\u{5b57}\x1b[m\r\n\x1b[2;8r\x1b[5;3Hin\x1b[?1049h\x1b[?25l\x1b[?2004h\x1b[?1002h\x1b[?1006hfull \x1b[48;2;1;2;3mx\x1b7\x1b[3;3H\u{2500}\x1b8y\x1b[?1049l\x1b[K\x1b(Bend\r\n\r\n\r\n\r\n\r\n\r\n\r\nlast".as_bytes();
        let new = || vt100::Parser::new_with_callbacks(10, 30, 50, Asks::default());
        let mut whole = new();
        whole.process(text);
        let bytes = |p: &vt100::Parser<Asks>| { let mut b = vec![]; p.screen().put(&mut b); b };
        for cut in 0..=text.len() {
            let mut a = new();
            a.process(&text[..cut]);
            let b = bytes(&a);
            let s = vt100::Screen::get(&mut Reader(&b)).unwrap();
            assert!(s.sound(), "{cut}");
            let mut c = new();
            *c.screen_mut() = s;
            c.process(half(&text[..cut]));
            c.process(&text[cut..]);
            assert!(bytes(&c) == bytes(&whole), "carried over at byte {cut}");
        }
        let b = bytes(&whole);
        for cut in (0..b.len()).step_by(7) { assert!(vt100::Screen::get(&mut Reader(&b[..cut])).is_none(), "cut at {cut}"); }
    }
}
