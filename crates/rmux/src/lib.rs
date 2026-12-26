//! The part of tmux that amux uses, one small process per terminal.
//!
//! tmux keeps every worker's terminal in one server: one CPU group (macOS shares
//! CPU by launchd job first), one lock-step event loop, and one crash that ends
//! all of them. Here each terminal is a process of its own that holds the pty,
//! the screen, the history and the log, and answers on a unix socket.
//!
//! Commands take tmux's own arguments, for the subset in `host::run`. A caller in
//! Rust uses [`call`], which starts no process.
/// A command's own line on stderr, or nothing; a terminal's lines go by [`say`]. `eprintln!` panics when stderr cannot be written: on a full
/// disk the log failed, saying so failed, and the thread that read the program's output was
/// gone, so the terminal stood still for good (2026-12-25).
#[macro_export]
macro_rules! say { ($($t:tt)*) => { $crate::said(format_args!($($t)*)) } }

#[doc(hidden)]
pub fn said(line: std::fmt::Arguments<'_>) -> bool {
    use std::io::Write;
    writeln!(std::io::stderr(), "{line}").is_ok()
}

pub mod front;
pub mod handover;
pub mod host;
pub mod keys;
pub mod log;
pub mod nap;
pub mod wire;

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Exit status and output, as a spawned `tmux` would give them.
pub type Answer = (u8, Vec<u8>);

/// A file stem for a terminal. A socket path holds 103 bytes on macOS, so a long
/// name is cut and told apart by a hash of the whole.
fn stem(name: &str) -> String {
    if name.len() <= 40 { return name.to_string() }
    let cut: String = name.chars().take(28).collect();
    format!("{cut}~{:08x}", hash(name) as u32)
}

fn hash(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

pub fn socket(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.sock", stem(name)))
}

/// The record a terminal leaves while it lives: its pid, its name.
pub fn record(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.run", stem(name)))
}

/// Names become file names: tmux refuses `:` and `.` in them too.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 200 && !n.starts_with(['.', '=', '%', '-']) && !n.chars().any(|c| c.is_control() || matches!(c, '/' | ':' | '~'))
}

/// `=name:` / `=name` / `name` / `%name` (a pane's own `$TMUX_PANE`).
pub fn target(t: &str) -> &str {
    let t = t.strip_prefix(['=', '%', '$', '@']).unwrap_or(t);
    t.split(':').next().unwrap_or(t)
}

/// [`target`], where `%123` is the terminal whose process is 123: `$TMUX_PANE`, which
/// stays right when the terminal is renamed.
pub fn resolve(dir: &Path, t: &str) -> String {
    let n = target(t);
    match t.strip_prefix(['%', '$', '@']).and_then(|_| n.parse::<i32>().ok()) {
        Some(pid) => records(dir).into_iter().find(|r| r.0 == pid).map_or_else(|| n.to_string(), |r| r.1),
        None => n.to_string(),
    }
}

/// One command to one terminal. An error is "no such terminal" or no answer in
/// `timeout`; the two are told apart by its kind (NotFound / TimedOut).
pub fn call(dir: &Path, name: &str, args: &[&str], timeout: Duration) -> std::io::Result<Answer> {
    let mut s = UnixStream::connect(socket(dir, name))?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    wire::send(&mut s, 0, &wire::join(args))?;
    wire::recv(&mut s)
}

static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// A line about a terminal. Its host writes to the folder's `rmux.log`; a command, to stderr.
pub(crate) fn say(line: &str) {
    use std::io::Write;
    let line = match NAME.get() {
        Some(n) => format!("{} rmux terminal={n} pid={} {line}\n", log::local_time(), std::process::id()),
        None => format!("rmux {line}\n"),
    };
    // Not eprintln: on a full disk that is a panic, and a log must not end a terminal.
    let _ = std::io::stderr().write_all(line.as_bytes());
}

/// From here on this process writes what goes wrong to `DIR/rmux.log`, shared by the
/// folder's terminals. The file it started with is deleted once it answers.
pub(crate) fn keep_log(dir: &Path, name: &str) {
    use std::os::fd::AsRawFd;
    const MAX: u64 = 4 << 20;
    let path = dir.join("rmux.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX) {
        if let Err(e) = std::fs::rename(&path, dir.join("rmux.log.1")) { say(&format!("verdict=log_not_rolled error={e}")); }
    }
    match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        // SAFETY: puts an open file in place of this process's stderr.
        Ok(f) => { unsafe { libc::dup2(f.as_raw_fd(), 2) }; }
        Err(e) => say(&format!("verdict=log_not_opened error={e}")),
    }
    if NAME.set(name.to_string()).is_ok() {
        std::panic::set_hook(Box::new(|p| say(&format!("verdict=fault at={} what={}", p.location().map_or_else(String::new, |l| l.to_string()), p.payload_as_str().unwrap_or("")))));
    }
}

/// Put `exe` in place of the program a terminal runs, under its worker. The answer is
/// the new program's build. A host from before this could is told by "unknown command".
pub fn update(dir: &Path, name: &str, exe: &Path) -> std::io::Result<Answer> {
    call(dir, name, &["update-host", &exe.to_string_lossy()], Duration::from_secs(30))
}

fn records(dir: &Path) -> Vec<(i32, String)> {
    let mut v: Vec<(i32, String)> = std::fs::read_dir(dir).into_iter().flatten().flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "run"))
        .filter_map(|e| {
            let t = std::fs::read_to_string(e.path()).ok()?;
            let (p, n) = t.lines().next()?.split_once(' ')?;
            Some((p.parse().ok()?, n.to_string()))
        }).collect();
    v.sort_by(|a, b| a.1.cmp(&b.1));
    v
}

/// Whether a process runs. One that ended and that nobody has collected does not: in a
/// container whose first process never does, a killed terminal read as alive for good.
pub fn alive(pid: i32) -> bool {
    #[cfg(not(target_os = "macos"))]
    if std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| s.rsplit_once(')').is_some_and(|(_, r)| r.trim_start().starts_with(['Z', 'X']))) { return false }
    // SAFETY: signal 0 only asks whether the process exists.
    pid > 0 && (unsafe { libc::kill(pid, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

/// Every terminal with a record here, running or not.
pub fn recorded(dir: &Path) -> Vec<String> {
    records(dir).into_iter().map(|r| r.1).collect()
}

/// The process of one terminal, by its record.
pub fn pid(dir: &Path, name: &str) -> Option<i32> {
    std::fs::read_to_string(record(dir, name)).ok()?.split_once(' ')?.0.parse().ok()
}

/// The terminals whose process runs, whether or not they answer.
pub fn living(dir: &Path) -> Vec<String> {
    records(dir).into_iter().filter(|(p, _)| alive(*p)).map(|r| r.1).collect()
}

/// The terminals here, by name.
pub fn names(dir: &Path) -> Vec<String> {
    records(dir).into_iter().filter(|(p, n)| alive(*p) && UnixStream::connect(socket(dir, n)).is_ok()).map(|r| r.1).collect()
}

/// Terminals whose process ended without closing them: a crash or a reboot. The
/// caller starts their workers again, then calls [`forget`].
pub fn crashed(dir: &Path) -> Vec<String> {
    records(dir).into_iter().filter(|(p, n)| !alive(*p) || UnixStream::connect(socket(dir, n)).is_err() && !alive(*p)).map(|r| r.1).collect()
}

/// Delete a file. One that is not there is fine; one that stays is said, because the
/// next terminal of that name would find it.
pub fn remove(path: impl AsRef<Path>) {
    let p = path.as_ref();
    if let Err(e) = std::fs::remove_file(p) {
        if e.kind() != std::io::ErrorKind::NotFound { say(&format!("verdict=file_not_removed path={} error={e}", p.display())); }
    }
}

/// End a connection both ways. The other side may have ended it first.
pub(crate) fn hang_up(s: &std::os::unix::net::UnixStream) {
    if let Err(e) = s.shutdown(std::net::Shutdown::Both) {
        if e.kind() != std::io::ErrorKind::NotConnected { say(&format!("verdict=hang_up_failed error={e}")); }
    }
}

pub fn forget(dir: &Path, name: &str) {
    if records(dir).iter().any(|(p, n)| n == name && !alive(*p)) {
        // launchd still lists the job of a host that was killed.
        if let Some(job) = std::fs::read_to_string(record(dir, name)).ok().and_then(|t| t.lines().nth(1).map(str::to_string)) {
            front::bootout(&job);
        }
        for f in [record(dir, name), socket(dir, name)] { crate::remove(f); }
    }
}
