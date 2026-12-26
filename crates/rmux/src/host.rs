//! One terminal: the pty, the screen and its history, the log, and the socket.
use crate::{handover::{self, Live}, keys, log::Log, nap::{Line, Nap}, wire, Answer};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::time::Duration;

pub struct Spec {
    pub name: String,
    pub dir: PathBuf,
    pub cwd: PathBuf,
    pub cols: u16,
    pub rows: u16,
    pub history: usize,
    /// What every program here starts from.
    pub base: Vec<(String, String)>,
    /// This terminal's own variables (`-e`, `set-environment`): what
    /// `show-environment` answers, and what wins over `base`.
    pub env: Vec<(String, String)>,
    pub argv: Vec<String>,
    pub remain: bool,
    /// The program's umask; the host's own files are private.
    pub umask: u16,
    /// This host's launchd job, to be removed with it.
    pub job: Option<String>,
    /// The description this came from, removed when the terminal answers: whoever
    /// asked for it waits on that.
    pub said: PathBuf,
    pub fleet: bool,
}

/// Questions a program asks its terminal. tmux answers these itself too.
#[derive(Default)]
pub struct Asks { pub reply: Vec<u8> }

impl vt100::Callbacks for Asks {
    fn unhandled_csi(&mut self, s: &mut vt100::Screen, i1: Option<u8>, _i2: Option<u8>, p: &[&[u16]], c: char) {
        let first = p.first().and_then(|x| x.first()).copied().unwrap_or(0);
        match (i1, c, first) {
            (None, 'c', 0) => self.reply.extend(b"\x1b[?1;2c"),
            (Some(b'>'), 'c', 0) => self.reply.extend(b"\x1b[>84;0;0c"),
            (Some(b'>'), 'q', 0) => self.reply.extend(format!("\x1bP>|rmux {}\x1b\\", env!("CARGO_PKG_VERSION")).bytes()),
            (None, 'n', 5) => self.reply.extend(b"\x1b[0n"),
            (None, 'n', 6) => {
                let (r, c) = s.cursor_position();
                self.reply.extend(format!("\x1b[{};{}R", r + 1, c + 1).bytes());
            }
            _ => {}
        }
    }
}

struct State {
    parser: vt100::Parser<Asks>,
    env: BTreeMap<String, String>,
    size: (u16, u16),
    child: i32,
    dead: Option<i32>, // a wait status
    ended: u64,
    log: Option<Log>,
    /// `pipe-pane` to a program other than the log.
    pipe: Option<(SyncSender<Vec<u8>>, i32)>,
    viewers: Vec<Viewer>,
    /// Goes up whenever the picture may have changed (`wait-change`).
    version: u64,
    created: u64,
    activity: u64,
    /// The name may change (`rename-session`); `spec.name` is the first one.
    name: String,
    window: String,
    remain: bool,
    /// `window-size manual`: a viewer does not change the size.
    manual: bool,
    closing: bool,
    /// Its program is being ended for another (`respawn-pane -k`): that is not its end.
    respawning: bool,
    /// The last bytes printed: they may end inside a sequence (`handover::half`).
    recent: Vec<u8>,
}

struct Viewer {
    id: u64,
    out: SyncSender<Vec<u8>>,
    /// Gets what the program prints, as it prints it. Otherwise [`Host::fit`] draws for it.
    raw: bool,
}

pub struct Host {
    spec: Spec, master: AtomicI32, state: Mutex<State>, typing: Mutex<()>, waiting: Condvar, changed: Condvar,
    /// Answers to the program's questions, on their way to it, and how many are.
    answers: SyncSender<Vec<u8>>,
    unanswered: AtomicU64,
    /// Held while the socket and the record are made, renamed or removed.
    files: Mutex<()>,
    /// The one its socket leads to. Another takes its place when the socket was deleted.
    listener: Mutex<Arc<UnixListener>>,
    /// Open connections between two commands. They go on to the next program.
    callers: Mutex<Vec<RawFd>>,
    /// Held for one command and its answer, or one piece of output. The program is
    /// replaced only while nobody holds it.
    gate: RwLock<()>,
    build: String,
}

/// The most of `State::recent`: longer than any sequence worth finishing.
const RECENT: usize = 4096;
/// How long keys wait for a program that reads none. Under the 10 s a caller waits, so
/// it hears of the failure and nothing of a send it gave up on arrives later.
const TYPING: Duration = Duration::from_secs(8);
/// The same for the answer to a program's question. One that asks also reads.
const ANSWERING: Duration = Duration::from_millis(250);
/// How often a terminal looks whether its socket is still there.
const LOOK: Duration = Duration::from_secs(10);

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Wait until a terminal can be read or written, or `wait` passes.
fn ready(fd: RawFd, what: libc::c_short, wait: Duration) {
    let mut p = libc::pollfd { fd, events: what, revents: 0 };
    // SAFETY: one pollfd on this frame.
    unsafe { libc::poll(&mut p, 1, wait.as_millis() as libc::c_int) };
}

fn ok(b: impl Into<Vec<u8>>) -> Answer { (0, b.into()) }
fn bad(b: impl Into<Vec<u8>>) -> Answer { (1, b.into()) }

impl Host {
    fn new(spec: Spec, state: State, master: RawFd, listener: UnixListener) -> Arc<Host> {
        let (answers, asked) = sync_channel::<Vec<u8>>(64);
        let h = Arc::new(Host {
            spec, master: AtomicI32::new(master), state: Mutex::new(state), typing: Mutex::new(()), waiting: Condvar::new(), changed: Condvar::new(),
            answers, unanswered: AtomicU64::new(0), files: Mutex::new(()),
            listener: Mutex::new(Arc::new(listener)), callers: Mutex::new(vec![]), gate: RwLock::new(()), build: here(),
        });
        let to = h.clone();
        std::thread::spawn(move || while let Ok(b) = asked.recv() {
            let one = to.typing.lock().unwrap_or_else(|e| e.into_inner());
            let read = to.put(to.master.load(Ordering::SeqCst), &b, std::time::Instant::now(), ANSWERING);
            drop(one);
            let mut done = 1;
            // It reads none: the ones behind are as stale, and keys wait for this.
            if !read { while asked.try_recv().is_ok() { done += 1; } }
            to.unanswered.fetch_sub(done, Ordering::SeqCst);
        });
        h
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn touch(&self, st: &mut State) {
        st.version += 1;
        self.changed.notify_all();
    }

    /// The version once it is past `seen`, or as it is after `wait`. A watcher asks
    /// again with what it got, so it hears of every change and never polls. A
    /// terminal that is closing has left the list: there is no screen to go and read.
    fn wait_change(&self, seen: u64, wait: Duration) -> Answer {
        let (st, _) = self.changed.wait_timeout_while(self.lock(), wait, |s| s.version == seen && !s.closing).unwrap_or_else(|e| e.into_inner());
        if st.closing { return bad("the terminal is closing") }
        ok(st.version.to_string())
    }

    /// Start the program on a new pty. The pty and the fork are one libc call.
    fn spawn(&self, argv: &[String]) -> std::io::Result<()> {
        let c = |s: &str| CString::new(s).map_err(|_| std::io::Error::other("a NUL in the command"));
        let args: Vec<CString> = argv.iter().map(|a| c(a)).collect::<Result<_, _>>()?;
        let mut st = self.lock();
        let mut env: BTreeMap<String, String> = self.spec.base.iter().cloned().collect();
        env.extend(st.env.clone());
        let home = env.get("HOME").cloned().unwrap_or_else(|| "/".into());
        env.insert("TERM".into(), "screen-256color".into());
        // How a program finds the terminal it is in, and the terminals beside it.
        env.insert("TMUX_PANE".into(), format!("%{}", std::process::id()));
        // What tmux says about itself. Programs choose their colours, their clipboard
        // and their key handling by it, and rmux takes the same commands.
        env.insert("TMUX".into(), format!("{}/tmux,{},0", self.spec.dir.display(), std::process::id()));
        for (k, v) in [("COLORTERM", "truecolor"), ("TERM_PROGRAM", "tmux"), ("TERM_PROGRAM_VERSION", "3.6a")] { env.insert(k.into(), v.into()); }
        // The fleet's folder is the default; naming it would beat a TMUX_TMPDIR a
        // script sets for terminals of its own.
        if !self.spec.fleet { env.insert("RMUX_DIR".into(), self.spec.dir.to_string_lossy().into_owned()); }
        let search = env.get("PATH").cloned().unwrap_or_default();
        let env: Vec<CString> = env.iter().map(|(k, v)| c(&format!("{k}={v}"))).collect::<Result<_, _>>()?;
        let cwd = c(&self.spec.cwd.to_string_lossy())?;
        let home = c(&home)?;
        let umask = self.spec.umask;
        // `-zsh` is a login shell, by the oldest convention there is.
        let path = c(&find(argv[0].strip_prefix('-').unwrap_or(&argv[0]), &search))?;
        let ptrs = |v: &[CString]| v.iter().map(|a| a.as_ptr()).chain([std::ptr::null()]).collect::<Vec<_>>();
        let (av, ev) = (ptrs(&args), ptrs(&env));
        let mut ws = libc::winsize { ws_row: st.size.0, ws_col: st.size.1, ws_xpixel: 0, ws_ypixel: 0 };
        let mut m: RawFd = -1;
        // SAFETY: everything the child touches was built before the fork, and it
        // calls only async-signal-safe functions.
        let pid = unsafe { libc::forkpty(&mut m, std::ptr::null_mut(), std::ptr::null_mut(), &raw mut ws) };
        if pid < 0 { return Err(std::io::Error::last_os_error()) }
        if pid == 0 {
            unsafe {
                for s in 1..32 { libc::signal(s, libc::SIG_DFL); }
                libc::umask(umask as libc::mode_t);
                if libc::chdir(cwd.as_ptr()) != 0 { libc::chdir(home.as_ptr()); }
                libc::execve(path.as_ptr(), av.as_ptr(), ev.as_ptr());
                libc::_exit(127);
            }
        }
        // Not blocking: a program that reads nothing must not hold the thread that writes.
        unsafe {
            libc::fcntl(m, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(m, libc::F_SETFL, libc::fcntl(m, libc::F_GETFL) | libc::O_NONBLOCK);
        }
        let old = self.master.swap(m, Ordering::SeqCst);
        if old >= 0 { unsafe { libc::close(old) }; }
        st.child = pid;
        st.dead = None;
        Ok(())
    }

    /// Everything the program prints, until it ends. Returns its wait status.
    fn pump(&self) -> i32 {
        let (m, pid) = (self.master.load(Ordering::SeqCst), self.lock().child);
        let mut buf = vec![0u8; 65536];
        loop {
            // Waits before it takes the gate, and reads after: what the program printed is
            // in the kernel or on the screen, and never only here.
            wait_to_read(m);
            let here = self.gate.read().unwrap_or_else(|e| e.into_inner());
            // SAFETY: reads into a buffer of that length.
            let n = unsafe { libc::read(m, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                match std::io::Error::last_os_error().kind() {
                    std::io::ErrorKind::Interrupted => continue,
                    // Said to be there and is not. Not waited for under the gate.
                    std::io::ErrorKind::WouldBlock => { drop(here); std::thread::sleep(Duration::from_millis(1)); continue }
                    _ => {}
                }
            }
            if n <= 0 { break }
            let got = &buf[..n as usize];
            let mut st = self.lock();
            let over = (st.recent.len() + got.len()).saturating_sub(RECENT).min(st.recent.len());
            st.recent.drain(..over);
            st.recent.extend(&got[got.len().saturating_sub(RECENT)..]);
            // Whatever a program prints, its terminal goes on: a sequence the parser
            // cannot take costs the picture, which the program draws again.
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| st.parser.process(got))).is_err() {
                crate::say(&format!("verdict=screen_parser_reset bytes={}", got.len()));
                let (r, c) = st.size;
                st.parser = vt100::Parser::new_with_callbacks(r, c, self.spec.history, Asks::default());
            }
            st.activity = now();
            self.touch(&mut st);
            let reply = std::mem::take(&mut st.parser.callbacks_mut().reply);
            if let Some(Err(e)) = st.log.as_mut().map(|l| l.feed(got)) {
                // `pane_pipe` then reads 0, and the server arms the log again.
                crate::say(&format!("verdict=log_write_failed error={e}"));
                st.log = None;
            }
            if st.log.as_ref().is_some_and(Log::waiting) { self.waiting.notify_one(); }
            if st.pipe.as_ref().is_some_and(|(p, _)| matches!(p.try_send(got.to_vec()), Err(TrySendError::Disconnected(_)))) { st.pipe = None; }
            // A viewer that cannot keep up is let go; it never slows the program.
            if !st.viewers.is_empty() { st.viewers.retain(|v| !v.raw || v.out.try_send(got.to_vec()).is_ok()); }
            drop(st);
            // Never written from here: a program that asks and does not read the answer
            // would stop this thread, then itself, for good. Its unread answers are dropped.
            if !reply.is_empty() {
                self.unanswered.fetch_add(1, Ordering::SeqCst);
                if let Err(e) = self.answers.try_send(reply) {
                    self.unanswered.fetch_sub(1, Ordering::SeqCst);
                    if matches!(e, TrySendError::Disconnected(_)) { crate::say("verdict=answers_stopped"); }
                }
            }
            drop(here);
        }
        let mut status = 0;
        // SAFETY: reaps this process's own child.
        while unsafe { libc::waitpid(pid, &mut status, 0) } < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {}
        status
    }

    /// Write to the program. False when it ended, or read nothing for `patience`, counted
    /// from `since`.
    fn put(&self, m: RawFd, mut b: &[u8], mut since: std::time::Instant, patience: Duration) -> bool {
        while !b.is_empty() {
            // SAFETY: writes from a live slice.
            let n = unsafe { libc::write(m, b.as_ptr().cast(), b.len()) };
            if n > 0 { b = &b[n as usize..]; since = std::time::Instant::now(); continue }
            match std::io::Error::last_os_error().kind() {
                std::io::ErrorKind::Interrupted => {}
                std::io::ErrorKind::WouldBlock if since.elapsed() < patience => ready(m, libc::POLLOUT, Duration::from_millis(100)),
                _ => return false,
            }
        }
        true
    }

    /// Keys from one caller go in whole: two sends never mix.
    fn write_keys(&self, b: &[u8]) -> Answer {
        if self.lock().dead.is_some() { return bad("the program has ended") }
        let from = std::time::Instant::now();
        // The wait for other senders counts too: the caller has one clock.
        let _one = loop {
            match self.typing.try_lock() {
                Ok(g) => break g,
                Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(_) if from.elapsed() >= TYPING => { crate::say("verdict=keys_not_read bytes=0"); return bad("the program is not reading its input") }
                Err(_) => std::thread::sleep(Duration::from_millis(2)),
            }
        };
        if self.put(self.master.load(Ordering::SeqCst), b, from, TYPING) { return ok("") }
        if self.lock().dead.is_some() { return bad("the terminal is closed") }
        crate::say(&format!("verdict=keys_not_read bytes={}", b.len()));
        bad("the program is not reading its input")
    }

    fn resize(&self, rows: u16, cols: u16) {
        let mut st = self.lock();
        if rows == 0 || cols == 0 || st.size == (rows, cols) { return }
        st.size = (rows, cols);
        if st.parser.screen().alternate_screen() || st.parser.screen().size().1 == cols {
            // A full-screen program draws itself again.
            st.parser.screen_mut().set_size(rows, cols);
        } else {
            rewrap(&mut st.parser, rows, cols, self.spec.history);
        }
        let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: TIOCSWINSZ reads a winsize.
        unsafe { libc::ioctl(self.master.load(Ordering::SeqCst), libc::TIOCSWINSZ as _, &ws) };
        self.touch(&mut st);
    }

    /// Hang up on the program and on whatever it has in the foreground: a CLI a shell
    /// started has a group of its own, and Codex outlived its terminal, holding its
    /// conversation so that the next one could not open it (2026-12-25). What was put in
    /// the background is left alone, as tmux leaves it. The foreground group is returned.
    fn end_child(&self) -> i32 {
        let st = self.lock();
        if st.dead.is_some() || st.child <= 0 { return 0 }
        // SAFETY: asks the terminal for its foreground group, then signals the session this
        // process created, only while it lives.
        unsafe {
            let front = libc::tcgetpgrp(self.master.load(Ordering::SeqCst));
            for p in [-st.child, st.child, if front > 1 { -front } else { st.child }] { libc::kill(p, libc::SIGHUP); }
            front.max(0)
        }
    }

    /// Give the program and its foreground group a moment to save, then end what is left.
    fn finish_child(&self, front: i32) {
        // SAFETY: signal 0 only asks; the group was this terminal's a moment ago.
        let up = |g: i32| g > 1 && unsafe { libc::kill(-g, 0) } == 0;
        for _ in 0..100 {
            if self.lock().dead.is_some() && !up(front) { return }
            std::thread::sleep(Duration::from_millis(10));
        }
        let st = self.lock();
        // SAFETY: signals the session this process created, while it lives, and its foreground.
        unsafe {
            if st.dead.is_none() && st.child > 0 { libc::kill(-st.child, libc::SIGKILL); }
            if up(front) { libc::kill(-front, libc::SIGKILL); }
        }
    }

    fn format(&self, f: &str) -> String {
        let st = self.lock();
        let fg = if st.dead.is_some() { 0 } else { unsafe { libc::tcgetpgrp(self.master.load(Ordering::SeqCst)) } };
        let hist = st.parser.screen().history().len();
        let (sc, d) = (st.parser.screen(), st.dead);
        let exited = d.filter(|s| libc::WIFEXITED(*s)).map(|s| libc::WEXITSTATUS(s));
        let signal = d.filter(|s| libc::WIFSIGNALED(*s)).map(|s| libc::WTERMSIG(s));
        let show = |o: Option<i32>| o.map_or(String::new(), |v| v.to_string());
        let mut out = String::new();
        let f = &f.replace("#S", "#{session_name}").replace("#W", "#{window_name}").replace("#D", "#{pane_id}");
        let mut rest = f.as_str();
        while let Some(i) = rest.find("#{") {
            out.push_str(&rest[..i]);
            let Some(j) = rest[i..].find('}') else { break };
            out.push_str(&match &rest[i + 2..i + j] {
                "session_name" => st.name.clone(),
                "window_name" => st.window.clone(),
                // Its process: a name can change under a program that was told it.
                "pane_id" => format!("%{}", std::process::id()),
                "window_id" => format!("@{}", std::process::id()),
                "session_id" => format!("${}", std::process::id()),
                "window_index" | "pane_index" | "cursor_flag" => "0".into(),
                "session_windows" | "window_panes" => "1".into(),
                "pane_dead_time" => if d.is_some() { st.ended.to_string() } else { String::new() },
                "window-size" => if st.manual { "manual" } else { "latest" }.into(),
                "socket_path" => self.spec.dir.to_string_lossy().into_owned(),
                "version" => crate::front::VERSION.into(),
                "host_build" => self.build.clone(),
                "history_limit" => self.spec.history.to_string(),
                "pane_in_mode" => "0".into(),
                "pane_tty" => tty_name(self.master.load(Ordering::SeqCst)),
                "bracket_paste_flag" => (sc.bracketed_paste() as u8).to_string(),
                "pane_pid" => st.child.to_string(),
                "pid" => std::process::id().to_string(),
                "pane_dead" => (d.is_some() as u8).to_string(),
                "pane_dead_status" => show(exited),
                "pane_dead_signal" => show(signal),
                "pane_width" | "window_width" => st.size.1.to_string(),
                "pane_height" | "window_height" => st.size.0.to_string(),
                "history_size" => hist.to_string(),
                "session_created" => st.created.to_string(),
                "session_activity" | "window_activity" => st.activity.to_string(),
                "session_attached" => st.viewers.len().to_string(),
                "alternate_on" => (sc.alternate_screen() as u8).to_string(),
                "cursor_x" => sc.cursor_position().1.to_string(),
                "cursor_y" => sc.cursor_position().0.to_string(),
                "pane_pipe" => ((st.log.is_some() || st.pipe.is_some()) as u8).to_string(),
                "window_active" | "pane_active" => "1".into(),
                "pane_current_command" => proc_name(fg),
                "pane_current_path" => proc_cwd(fg),
                _ => String::new(),
            });
            rest = &rest[i + j + 1..];
        }
        out + rest
    }

    /// Write the terminal down and end. Refused while anything but its own idle
    /// shell runs in it, or a person looks at it.
    fn sleep(self: &Arc<Self>) -> Answer {
        let st = self.lock();
        if !st.viewers.is_empty() { return bad("a viewer is attached") }
        if st.dead.is_none() {
            // SAFETY: asks the terminal for its foreground group.
            let fg = unsafe { libc::tcgetpgrp(self.master.load(Ordering::SeqCst)) };
            // On Linux the prompt may be a shell inside its own: `has_children` tells.
            if (cfg!(target_os = "macos") && fg > 0 && fg != st.child) || has_children(st.child) { return bad("a program is still running in it") }
        }
        let (lines, history) = lines(st.parser.screen());
        let cwd = Some(proc_cwd(st.child)).filter(|c| !c.is_empty()).unwrap_or_else(|| self.spec.cwd.to_string_lossy().into_owned());
        let nap = Nap { name: st.name.clone(), cwd, rows: st.size.0, cols: st.size.1, created: st.created, lines, history };
        drop(st);
        if let Err(e) = nap.save(&self.spec.dir) { return bad(e.to_string()) }
        self.close();
        ok("")
    }

    /// One command in tmux's arguments. `;` separates several, run in order.
    pub fn run(self: &Arc<Self>, args: &[String]) -> Answer {
        let mut out = Vec::new();
        for one in args.split(|a| a == ";") {
            let (code, b) = self.one(one);
            out.extend(b);
            if code != 0 { return (code, out) }
        }
        (0, out)
    }

    fn one(self: &Arc<Self>, args: &[String]) -> Answer {
        let Some((verb, rest)) = args.split_first() else { return ok("") };
        let (mut flags, mut free) = (BTreeMap::new(), Vec::new());
        // Flags that take a value, per command, as tmux defines them.
        let with = match verb.as_str() {
            "capture-pane" => "tSEb", "send-keys" => "tN", "paste-buffer" => "tbs", "resize-window" => "txy",
            "list-panes" | "list-sessions" | "list-windows" | "list-clients" => "tFf", "detach-client" => "ts",
            "respawn-pane" => "tce", "display-message" => "tdcF", _ => "t",
        };
        let mut it = rest.iter();
        while let Some(a) = it.next() {
            match a.strip_prefix('-') {
                Some("-") => { free.extend(it.by_ref().cloned()); }
                Some(f) if !f.is_empty() && free.is_empty() => for (i, c) in f.char_indices() {
                    if with.contains(c) {
                        let v = &f[i + c.len_utf8()..];
                        flags.insert(c, if v.is_empty() { it.next().cloned().unwrap_or_default() } else { v.to_string() });
                        break;
                    }
                    flags.insert(c, String::new());
                },
                _ => free.push(a.clone()),
            }
        }
        let has = |c| flags.contains_key(&c);
        match verb.as_str() {
            "has-session" | "refresh-client" | "select-window" | "select-pane" => ok(""),
            "list-clients" => {
                let f = flags.get(&'F').cloned().unwrap_or_else(|| "#{client_name}: #{session_name}".into());
                let ids: Vec<u64> = self.lock().viewers.iter().map(|v| v.id).collect();
                ok(ids.iter().map(|i| self.format(&f.replace("#{client_name}", &format!("viewer-{i}"))) + "\n").collect::<String>())
            }
            "detach-client" => { self.lock().viewers.clear(); ok("") }
            "rename-window" => { if let Some(n) = free.first() { self.lock().window = n.clone(); } ok("") }
            "rename-session" => match free.first() {
                Some(n) if crate::valid_name(n) => self.rename(n),
                _ => bad("invalid session name"),
            },
            "set-option" | "set-window-option" => {
                let mut st = self.lock();
                match (free.first().map(String::as_str), free.get(1).map(String::as_str)) {
                    (Some("remain-on-exit"), v) => st.remain = v.is_none_or(|v| v != "off"),
                    (Some("window-size"), v) => st.manual = v == Some("manual"),
                    _ => {} // looks and names of a window nobody draws
                }
                ok("")
            }
            "wait-change" => {
                let n = |i: usize| free.get(i).and_then(|v: &String| v.parse::<u64>().ok()).unwrap_or(0);
                self.wait_change(n(0), Duration::from_millis(n(1).min(60_000)))
            }
            "pipe-pane" => self.pipe(free.first().filter(|c| !c.is_empty())),
            "display-message" | "list-sessions" | "list-panes" | "list-windows" => {
                let f = flags.get(&'F').or(free.first()).cloned().unwrap_or_else(|| "#{session_name}".into());
                ok(self.format(&f) + "\n")
            }
            "send-keys" => {
                let app = self.lock().parser.screen().application_cursor();
                let mut b = Vec::new();
                for k in &free {
                    match (has('l'), keys::bytes(k, app)) { (false, Some(v)) => b.extend(v), _ => b.extend(k.as_bytes()) }
                }
                self.write_keys(&b)
            }
            // load-buffer and paste-buffer in one: the text comes with the command.
            "paste-buffer" => {
                let br = has('p') && self.lock().parser.screen().bracketed_paste();
                self.write_keys(&keys::paste(&free.join(" "), br))
            }
            "capture-pane" => {
                let n = |k, dash: i64, none: i64| flags.get(&k).map_or(none, |v: &String| if v == "-" { dash } else { v.parse().unwrap_or(none) });
                let (lines, history) = lines(self.lock().parser.screen());
                let out = capture(&lines, history, n('S', i64::MIN, 0), n('E', i64::MAX, i64::MAX), has('e'), has('J'));
                if has('p') { ok(out) } else { bad("capture-pane needs -p") }
            }
            "resize-window" => {
                let (r, c) = self.lock().size;
                let n = |k, d| flags.get(&k).and_then(|v: &String| v.parse().ok()).unwrap_or(d);
                self.resize(n('y', r), n('x', c));
                self.lock().manual = true;
                ok("")
            }
            "set-environment" => {
                let mut st = self.lock();
                match (has('u'), free.as_slice()) {
                    (true, [k, ..]) => { st.env.remove(k); }
                    (false, [k, v, ..]) => { st.env.insert(k.clone(), v.clone()); }
                    _ => return bad("usage: set-environment [-u] NAME [VALUE]"),
                }
                ok("")
            }
            "show-environment" => {
                let st = self.lock();
                let line = |k: &str, v: &str| if has('s') { format!("{k}='{}'; export {k};\n", v.replace('\'', "'\\''")) } else { format!("{k}={v}\n") };
                match free.first() {
                    Some(k) => st.env.get(k).map_or_else(|| bad(format!("unknown variable: {k}\n")), |v| ok(line(k, v))),
                    None => ok(st.env.iter().map(|(k, v)| line(k, v)).collect::<String>()),
                }
            }
            "clear-history" => {
                let mut st = self.lock();
                let (r, c) = st.size;
                let now = st.parser.screen().state_formatted();
                st.parser = vt100::Parser::new_with_callbacks(r, c, self.spec.history, Asks::default());
                st.parser.process(&now);
                self.touch(&mut st);
                ok("")
            }
            "respawn-pane" => {
                let argv = if free.is_empty() { self.spec.argv.clone() } else { command(free, self.spec.base.iter().find(|(k, _)| k == "SHELL").map(|(_, v)| v)) };
                if self.lock().dead.is_none() {
                    if !has('k') { return bad("the program is still running") }
                    let pid = { let mut st = self.lock(); st.respawning = true; st.child };
                    // SAFETY: the terminal's foreground group, and the session this process created.
                    unsafe {
                        let front = libc::tcgetpgrp(self.master.load(Ordering::SeqCst));
                        if front > 1 { libc::kill(-front, libc::SIGKILL); }
                        libc::kill(-pid, libc::SIGKILL);
                    }
                    for _ in 0..200 { if self.lock().dead.is_some() { break } std::thread::sleep(Duration::from_millis(5)); }
                }
                let started = self.spawn(&argv);
                self.lock().respawning = false;
                match started {
                    Ok(()) => { self.watch(); ok("") }
                    Err(e) => { if !self.lock().remain { self.close(); } bad(e.to_string()) }
                }
            }
            "sleep-session" => self.sleep(),
            "kill-session" | "kill-pane" | "kill-window" => { self.close(); ok("") }
            _ => bad(format!("unknown command: {verb}")),
        }
    }

    /// Gone from the list at once, so its name is free; the program then has a
    /// moment to save after its hangup.
    fn close(self: &Arc<Self>) {
        if std::mem::replace(&mut self.lock().closing, true) { return }
        crate::say("verdict=terminal_closed");
        self.unlist();
        self.changed.notify_all();
        let front = self.end_child();
        let h = self.clone();
        std::thread::spawn(move || { h.finish_child(front); h.exit(); });
    }

    fn unlist(&self) {
        let _files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        let name = self.lock().name.clone();
        for f in [crate::socket(&self.spec.dir, &name), crate::record(&self.spec.dir, &name)] { crate::remove(f); }
    }

    fn exit(&self) -> ! {
        if let Some(Err(e)) = self.lock().log.as_mut().map(Log::finish) { crate::say(&format!("verdict=log_write_failed error={e}")); }
        if let Some(job) = &self.spec.job { crate::front::remove_job(job); }
        std::process::exit(0)
    }

    fn rename(&self, to: &str) -> Answer {
        let _files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        let from = self.lock().name.clone();
        let (a, b) = (crate::socket(&self.spec.dir, &from), crate::socket(&self.spec.dir, to));
        if UnixStream::connect(&b).is_ok() { return bad(format!("duplicate session: {to}")) }
        if let Err(e) = std::fs::rename(&a, &b).and_then(|()| self.note(&crate::record(&self.spec.dir, to), to)) {
            return bad(e.to_string());
        }
        crate::remove(crate::record(&self.spec.dir, &from));
        self.lock().name = to.to_string();
        ok("")
    }

    /// `pipe-pane`: the worker's log is written here; any other command gets the
    /// output on its stdin, as tmux gives it. No command stops both.
    fn pipe(self: &Arc<Self>, cmd: Option<&String>) -> Answer {
        let mut st = self.lock();
        if let Some(Err(e)) = st.log.as_mut().map(Log::finish) { crate::say(&format!("verdict=log_write_failed error={e}")); }
        (st.log, st.pipe) = (None, None);
        let Some(cmd) = cmd else { return ok("") };
        if let Some((path, max, raw, flush)) = crate::front::log_request(cmd) {
            return match Log::open(path.into(), max, raw, Duration::from_millis(flush)) {
                Ok(l) => { st.log = Some(l); ok("") }
                Err(e) => bad(e.to_string()),
            };
        }
        let child = std::process::Command::new("/bin/sh").args(["-c", cmd]).env_clear().envs(self.spec.base.iter().cloned()).envs(&st.env)
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
        match child {
            Ok(mut c) => {
                let (tx, rx) = sync_channel::<Vec<u8>>(4096);
                st.pipe = Some((tx, c.id() as i32));
                std::thread::spawn(move || {
                    if let Some(mut i) = c.stdin.take() { while let Ok(b) = rx.recv() { if i.write_all(&b).is_err() { break } } }
                    if let Err(e) = c.wait() { crate::say(&format!("verdict=pipe_command_lost error={e}")); }
                });
                ok("")
            }
            Err(e) => bad(e.to_string()),
        }
    }

    fn watch(self: &Arc<Self>) {
        let h = self.clone();
        std::thread::spawn(move || {
            // A fault here would leave a terminal that looks alive and shows nothing.
            let status = loop {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h.pump())) {
                    Ok(s) => break s,
                    Err(_) => { crate::say("verdict=terminal_reader_restarted"); h.lock().log = None; }
                }
            };
            let mut st = h.lock();
            (st.dead, st.ended) = (Some(status), now());
            if !st.closing && !st.respawning {
                if libc::WIFSIGNALED(status) { crate::say(&format!("verdict=program_ended signal={}", libc::WTERMSIG(status))); } else { crate::say(&format!("verdict=program_ended code={}", libc::WEXITSTATUS(status))); }
            }
            h.touch(&mut st);
            if let Some(Err(e)) = st.log.as_mut().map(Log::finish) { crate::say(&format!("verdict=log_write_failed error={e}")); }
            let (stay, closing) = (st.remain || st.respawning, st.closing);
            if !stay { st.viewers.clear(); }
            drop(st);
            if !stay && !closing { h.unlist(); h.exit(); }
        });
    }

    /// Lines that wait for their end, and the files others find this terminal by.
    fn clock(self: Arc<Self>) {
        std::thread::spawn(move || {
            let mut seen = std::time::Instant::now();
            loop {
                let st = self.lock();
                let busy = st.log.as_ref().is_some_and(Log::waiting);
                let wait = if busy { Duration::from_millis(250) } else { LOOK };
                let (mut st, _) = self.waiting.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner());
                if busy { if let Some(Err(e)) = st.log.as_mut().map(Log::tick) { crate::say(&format!("verdict=log_write_failed error={e}")); st.log = None; } }
                drop(st);
                if seen.elapsed() >= LOOK { seen = std::time::Instant::now(); self.look(); }
            }
        });
    }

    /// Put back a socket or a record that something deleted: the program still runs, and
    /// without them it would be started a second time beside itself. A terminal ends for
    /// want of its folder only when the home it belongs to is gone too (a test that is over).
    fn look(self: &Arc<Self>) {
        // A change of program takes the socket with it, so it waits for this.
        let _here = self.gate.read().unwrap_or_else(|e| e.into_inner());
        if !self.spec.dir.is_dir() && !(self.spec.fleet && crate::front::home(&self.spec.base.iter().cloned().collect()).is_dir()) { return self.close() }
        let _files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        let (name, closing) = { let st = self.lock(); (st.name.clone(), st.closing) };
        let (path, record) = (crate::socket(&self.spec.dir, &name), crate::record(&self.spec.dir, &name));
        if closing || (path.exists() && record.exists()) { return }
        use std::os::unix::fs::DirBuilderExt;
        let back = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.spec.dir).and_then(|()| {
            if !path.exists() {
                *self.listener.lock().unwrap_or_else(|e| e.into_inner()) = Arc::new(UnixListener::bind(&path)?);
                let h = self.clone();
                std::thread::spawn(move || h.accept());
            }
            self.note(&record, &name)
        });
        match back { Ok(()) => crate::say("verdict=terminal_files_restored"), Err(e) => crate::say(&format!("verdict=terminal_files_lost error={e}")) }
    }

    fn note(&self, record: &std::path::Path, name: &str) -> std::io::Result<()> {
        std::fs::write(record, format!("{} {name}\n{}\n", std::process::id(), self.spec.job.as_deref().unwrap_or("")))
    }

    /// Show the terminal to a person: the screen now, then everything new. Frames
    /// from the viewer are keys (status 0) or a size (status 1).
    fn view(self: &Arc<Self>, mut s: UnixStream, here: std::sync::RwLockReadGuard<'_, ()>) {
        let (tx, rx) = sync_channel::<Vec<u8>>(1024);
        static ID: AtomicU64 = AtomicU64::new(1);
        let id = ID.fetch_add(1, Ordering::Relaxed);
        // A worker's size is its own: what it prints at the width of whoever looks in stays
        // that wide for everyone after (owner, 2026-12-25). Any other terminal takes its
        // viewer's size, as tmux does.
        let fits = self.spec.fleet;
        let was = self.lock().size;
        // The history first, so the viewer's own terminal can scroll back through it.
        let first = {
            let mut st = self.lock();
            let sc = st.parser.screen();
            let mut b = b"\x1b[H\x1b[2J".to_vec();
            if !sc.alternate_screen() {
                for k in sc.history().iter().skip(sc.history().len().saturating_sub(VIEW_HISTORY)) { b.extend(&k.bytes[..]); b.extend(b"\x1b[m\r\n"); }
                b.extend(b"\r\n".repeat(st.size.0 as usize));
            }
            if !fits { b.extend(st.parser.screen().state_formatted()); }
            st.viewers.push(Viewer { id, out: tx, raw: !fits });
            b
        };
        // Counted as a viewer: from here the program is not replaced.
        drop(here);
        let want = Arc::new(Mutex::new((0u16, 0u16)));
        if fits {
            let (h, want) = (self.clone(), want.clone());
            std::thread::spawn(move || h.fit(id, &want));
        }
        let Ok(mut w) = s.try_clone() else { return };
        std::thread::spawn(move || {
            if w.write_all(&first).is_err() { return }
            while let Ok(b) = rx.recv() { if w.write_all(&b).is_err() { return } }
            crate::hang_up(&w);
        });
        while let Ok((kind, b)) = wire::recv(&mut s) {
            match (kind, b.as_slice()) {
                (1, [a, b, c, d]) if fits => {
                    *want.lock().unwrap_or_else(|e| e.into_inner()) = (u16::from_le_bytes([*a, *b]), u16::from_le_bytes([*c, *d]));
                    self.changed.notify_all();
                }
                (1, [a, b, c, d]) if !self.lock().manual => self.resize(u16::from_le_bytes([*a, *b]), u16::from_le_bytes([*c, *d])),
                (0, keys) => { self.write_keys(keys); }
                _ => {}
            }
        }
        let last = { let mut st = self.lock(); st.viewers.retain(|v| v.id != id); st.viewers.is_empty() };
        self.changed.notify_all();
        // A full-screen program was given this viewer's size (`fit`).
        if fits && last { self.resize(was.0, was.1); }
        crate::hang_up(&s);
    }

    /// Draw a worker's terminal for one viewer, in the viewer's own size, until it leaves.
    /// At the same size it is passed what the program prints. A full-screen program lays
    /// itself out by its size, so it is given the viewer's, and its own again after.
    fn fit(self: Arc<Self>, id: u64, want: &Mutex<(u16, u16)>) {
        let size = || *want.lock().unwrap_or_else(|e| e.into_inner());
        let (mut seen, mut drawn, mut shown): (u64, (u16, u16), Option<vt100::Screen>) = (0, (0, 0), None);
        // Asked once for each size: two viewers of a full-screen program would else take turns.
        let mut asked = (0, 0);
        loop {
            let (mut st, _) = self.changed.wait_timeout_while(self.lock(), Duration::from_secs(5), |s| {
                s.version == seen && size() == drawn && s.viewers.iter().any(|v| v.id == id)
            }).unwrap_or_else(|e| e.into_inner());
            let now = size();
            if !st.viewers.iter().any(|v| v.id == id) { return }
            if now.0 == 0 || now.1 == 0 || (st.version == seen && now == drawn) { continue }
            let full = st.parser.screen().alternate_screen();
            if !full { asked = (0, 0); }
            if full && now != st.size && asked != now && !st.manual {
                asked = now;
                drop(st);
                self.resize(now.0, now.1);
                continue;
            }
            let raw = now == st.size;
            let was_raw = st.viewers.iter().any(|v| v.id == id && v.raw);
            let mut b = vec![];
            if raw && (!was_raw || drawn != now) {
                b = b"\x1b[H\x1b[2J".to_vec();
                b.extend(st.parser.screen().state_formatted());
                shown = None;
            } else if !raw {
                let next = fitted(st.parser.screen(), now.0, now.1);
                b = match &shown { Some(p) if drawn == now => next.state_diff(p), _ => [b"\x1b[H\x1b[2J".to_vec(), next.state_formatted()].concat() };
                shown = Some(next);
            }
            (seen, drawn) = (st.version, now);
            // Under the lock, so nothing the program prints comes between.
            st.viewers.retain_mut(|v| { if v.id != id { return true } v.raw = raw; b.is_empty() || v.out.try_send(std::mem::take(&mut b)).is_ok() });
            drop(st);
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Answer whoever comes by the socket as it is now, for good.
    fn accept(self: &Arc<Self>) {
        let l = self.listener.lock().unwrap_or_else(|e| e.into_inner()).clone();
        loop {
            // As in `pump`: a caller waits in the kernel, or is on the list. Taken and not
            // yet listed, it would be hung up on by a change of program.
            wait_to_read(l.as_raw_fd());
            let here = self.gate.read().unwrap_or_else(|e| e.into_inner());
            match l.accept() {
                Ok((s, _)) => {
                    let (h, fd) = (self.clone(), s.as_raw_fd());
                    let callers = || self.callers.lock().unwrap_or_else(|e| e.into_inner());
                    callers().push(fd);
                    // Out of threads, the caller hears a closed connection; the terminal goes on.
                    if let Err(e) = std::thread::Builder::new().spawn(move || h.serve(s)) {
                        callers().retain(|f| *f != fd);
                        crate::say(&format!("verdict=caller_refused error={e}"));
                    }
                }
                // Out of open files, or the caller left: a moment, not a spin.
                Err(e) => { drop(here); crate::say(&format!("verdict=accept_failed error={e}")); std::thread::sleep(Duration::from_millis(500)); }
            }
        }
    }

    fn serve(self: &Arc<Self>, mut s: UnixStream) {
        let fd = s.as_raw_fd();
        let listed = |on: bool| { let mut c = self.callers.lock().unwrap_or_else(|e| e.into_inner()); c.retain(|f| *f != fd); if on { c.push(fd); } };
        listed(true);
        let mut first = [0u8; 1];
        // SAFETY: looks at one byte and leaves it there, so a request is either not begun
        // or answered.
        while unsafe { libc::recv(fd, first.as_mut_ptr().cast(), 1, libc::MSG_PEEK) } > 0 {
            let here = self.gate.read().unwrap_or_else(|e| e.into_inner());
            let Ok((_, b)) = wire::recv(&mut s) else { break };
            let args = wire::split(&b);
            let (code, out) = match args.first().map(String::as_str) {
                Some("attach-session") => { listed(false); return self.view(s, here) }
                // Both wait, so they hold nobody up. A watcher is cut off and asks again.
                Some("wait-change") => { listed(false); drop(here); let a = self.run(&args); listed(true); a }
                Some("update-host") => { listed(false); drop(here); let a = self.update(args.get(1).map_or("", String::as_str), fd); listed(true); a }
                _ => self.run(&args),
            };
            if wire::send(&mut s, code, &out).is_err() { break }
        }
        // Off the list and closed as one step: a change of program finds it open or gone.
        let _here = self.gate.read().unwrap_or_else(|e| e.into_inner());
        listed(false);
        drop(s);
    }

    /// Everything here that is not in the kernel. The caller holds what may not change.
    fn live(&self, st: &State, asker: RawFd) -> Live {
        let s = &self.spec;
        let text = |p: &std::path::Path| p.to_string_lossy().into_owned();
        Live {
            dir: text(&s.dir), cwd: text(&s.cwd), first_name: s.name.clone(), cols: s.cols, rows: s.rows, history: s.history,
            base: s.base.clone(), own: s.env.clone(), argv: s.argv.clone(), umask: s.umask, job: s.job.clone(), fleet: s.fleet,
            screen: st.parser.screen().clone(), half: handover::half(&st.recent).to_vec(),
            env: st.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(), child: st.child, dead: st.dead, ended: st.ended,
            log: st.log.as_ref().map(Log::part), version: st.version, created: st.created, activity: st.activity,
            name: st.name.clone(), window: st.window.clone(), remain: st.remain, manual: st.manual,
            master: self.master.load(Ordering::SeqCst), listener: self.listener.lock().unwrap_or_else(|e| e.into_inner()).as_raw_fd(),
            callers: self.callers.lock().unwrap_or_else(|e| e.into_inner()).clone(), asker,
        }
    }

    /// Go on as the program `exe`. It answers `asker` once it is this terminal; what
    /// returns here is why it did not happen, with nothing changed.
    fn update(&self, exe: &str, asker: RawFd) -> Answer {
        let exe = std::path::Path::new(exe);
        if handover::build(exe).is_none() { return bad("no such program") }
        let busy = |st: &State| if st.closing { Some("the terminal is closing") } else if !st.viewers.is_empty() { Some("a viewer is attached") } else if st.pipe.is_some() { Some("its output goes to a program") } else { None };
        let first = { let st = self.lock(); if let Some(why) = busy(&st) { return bad(why) } self.live(&st, asker) };
        if let Err(e) = first.save(&self.spec.dir).and_then(|f| handover::proven(exe, &f)) { return bad(e.to_string()) }
        let end = std::time::Instant::now() + Duration::from_secs(3);
        let _alone = loop {
            match self.gate.try_write() {
                Ok(g) => break g,
                Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(_) if std::time::Instant::now() > end => return bad("the terminal is busy"),
                Err(_) => std::thread::sleep(Duration::from_millis(1)),
            }
        };
        // The program prints and asks nothing new to us now; what it asked is answered first.
        while self.unanswered.load(Ordering::SeqCst) > 0 {
            if std::time::Instant::now() > end + Duration::from_secs(1) { return bad("the terminal is busy") }
            std::thread::sleep(Duration::from_millis(1));
        }
        let _keys = self.typing.lock().unwrap_or_else(|e| e.into_inner());
        let st = self.lock();
        if let Some(why) = busy(&st) { return bad(why) }
        let live = self.live(&st, asker);
        match live.save(&self.spec.dir) {
            Ok(f) => { let e = handover::become_program(exe, &live, &f); crate::say(&format!("verdict=host_not_updated error={e}")); bad(e.to_string()) }
            Err(e) => bad(e.to_string()),
        }
    }
}

/// Lay the history and the screen out again at a new width, as tmux does: a line
/// the terminal had wrapped is one line, and the cursor stays on its character.
pub fn rewrap(p: &mut vt100::Parser<Asks>, rows: u16, cols: u16, keep: usize) {
    let modes = p.screen().input_mode_formatted();
    let hidden = p.screen().hide_cursor();
    let (cur_row, cur_col) = p.screen().cursor_position();
    let sc = p.screen();
    // Whole lines: their bytes, and their width in cells.
    let mut lines: Vec<(Vec<u8>, usize)> = vec![(vec![], 0)];
    let mut add = |bytes: &[u8], width: u16, wrapped: bool| {
        let l = lines.len() - 1;
        let at = (l, lines[l].1);
        lines[l].0.extend(bytes);
        lines[l].0.extend(b"\x1b[m");
        lines[l].1 += width as usize;
        if !wrapped { lines.push((vec![], 0)); }
        at
    };
    for k in sc.history() { add(&k.bytes, k.width, k.wrapped); }
    let mut cursor = (0, 0);
    for i in 0..p.screen().size().0 {
        let wrapped = sc.row_wrapped(i);
        let (bytes, used) = sc.line(i);
        let (l, before) = add(&bytes, used, wrapped);
        if i == cur_row { cursor = (l, before + cur_col as usize); }
    }
    while lines.len() > cursor.0 + 1 && lines.last().is_some_and(|l| l.1 == 0) { lines.pop(); }
    let mut new = vt100::Parser::new_with_callbacks(rows, cols, keep, Asks::default());
    for (i, l) in lines.iter().enumerate() {
        if i > 0 { new.process(b"\r\n"); }
        new.process(&l.0);
    }
    let w = cols as usize;
    let tall = |n: usize| n.div_ceil(w).max(1);
    // Rows from the last one up to the cursor's.
    let below: usize = lines[cursor.0 + 1..].iter().map(|l| tall(l.1)).sum();
    let own = tall(lines[cursor.0].1);
    let (r, c) = if cursor.1 >= own * w { (own - 1, w - 1) } else { (cursor.1 / w, cursor.1 % w) };
    let up = below + own - 1 - r.min(own - 1);
    let end = new.screen().cursor_position().0 as usize;
    new.process(format!("\x1b[{};{}H", end.saturating_sub(up) + 1, c + 1).as_bytes());
    new.process(&modes);
    if hidden { new.process(b"\x1b[?25l"); }
    *p = new;
}

/// A screen laid out in another size: long lines wrap, the last rows are the ones kept,
/// and a rule drawn across the whole width is as wide as the new one.
fn fitted(sc: &vt100::Screen, rows: u16, cols: u16) -> vt100::Screen {
    let (r, c) = sc.size();
    let mut t = vt100::Parser::new_with_callbacks(r, c, 0, Asks::default());
    t.process(&sc.state_formatted());
    for i in (0..r).filter(|_| cols < c) {
        let mut text = Vec::new();
        plain(&sc.line(i).0, &mut text, true);
        let text = String::from_utf8_lossy(&text);
        if text.chars().filter(|x| *x == '\u{2500}').count() * 2 > c as usize { t.process(format!("\x1b[{};{}H\x1b[K", i + 1, cols + 1).as_bytes()); }
    }
    let (y, x) = sc.cursor_position();
    t.process(format!("\x1b[{};{}H", y + 1, x + 1).as_bytes());
    rewrap(&mut t, rows, cols, 0);
    t.screen().clone()
}

/// Everything on a screen, history first, and how much of it is history.
fn lines(sc: &vt100::Screen) -> (Vec<Line>, usize) {
    let mut v: Vec<Line> = sc.history().iter().map(|k| Line { bytes: k.bytes.to_vec(), width: k.width, wrapped: k.wrapped }).collect();
    let n = v.len();
    v.extend((0..sc.size().0).map(|i| { let (bytes, width) = sc.line(i); Line { bytes, width, wrapped: sc.row_wrapped(i) } }));
    (v, n)
}

/// A sleeping terminal from captured text (`capture-pane -p -e -J -S -`).
pub fn nap_of(name: &str, cwd: &str, rows: u16, cols: u16, created: u64, text: &[u8]) -> Nap {
    let mut p = vt100::Parser::new(rows, cols, 50_000);
    let text = text.trim_ascii_end();
    for (i, l) in text.split(|b| *b == b'\n').enumerate() {
        if i > 0 { p.process(b"\r\n"); }
        p.process(l);
    }
    let (lines, history) = lines(p.screen());
    Nap { name: name.into(), cwd: cwd.into(), rows, cols, created, lines, history }
}

/// Lines `from` to `to` (0 is the top of the screen, -1 the newest line of
/// history), with colours or without, wrapped lines joined or not.
pub fn capture(lines: &[Line], history: usize, from: i64, to: i64, escapes: bool, join: bool) -> Vec<u8> {
    if lines.is_empty() { return vec![] }
    let at = |v: i64| (history as i64).saturating_add(v).clamp(0, lines.len() as i64 - 1) as usize;
    let (from, to) = (at(from).min(at(to)), at(from).max(at(to)));
    let mut out = Vec::new();
    for l in &lines[from..=to] {
        let on = join && l.wrapped;
        if escapes { out.extend(&l.bytes); } else { plain(&l.bytes, &mut out, !on); }
        if !on { out.push(b'\n'); }
    }
    out
}

/// Whether a process has any child that is not already dead. True when the
/// system does not say: a terminal never sleeps on a guess.
#[cfg(target_os = "macos")]
fn has_children(pid: i32) -> bool {
    extern "C" { fn proc_listchildpids(ppid: libc::pid_t, buffer: *mut libc::c_void, size: libc::c_int) -> libc::c_int; }
    let mut b = [0i32; 64];
    // SAFETY: the kernel writes at most the size given.
    unsafe { proc_listchildpids(pid, b.as_mut_ptr().cast(), std::mem::size_of_val(&b) as i32) != 0 }
}
#[cfg(not(target_os = "macos"))]
fn has_children(pid: i32) -> bool { works_in(std::path::Path::new("/proc"), pid) }

/// Whether something runs under the shell `pid`. The kernel's own list of children where
/// there is one; a kernel built without it is asked process by process. A shell waiting at
/// its prompt inside another (`sh -c /bin/sh`, where that sh does not replace itself) is
/// no work. What cannot be read is: a terminal is never put to sleep on a guess.
#[cfg(any(test, not(target_os = "macos")))]
fn works_in(proc: &std::path::Path, pid: i32) -> bool {
    // "pid (name) state ppid ...": a name can hold spaces and brackets, so from the last one.
    let stat = |p: i32| {
        let s = std::fs::read_to_string(proc.join(format!("{p}/stat"))).ok()?;
        let (state, rest) = s.rsplit_once(')')?.1.trim_start().split_once(' ')?;
        Some((state.to_string(), rest.split(' ').next()?.parse::<i32>().ok()?))
    };
    let children = |of: i32| -> Option<Vec<i32>> {
        let listed = std::fs::read_to_string(proc.join(format!("{of}/task/{of}/children"))).ok();
        let all: Vec<i32> = match listed {
            Some(s) => s.split_whitespace().filter_map(|p| p.parse().ok()).collect(),
            None => {
                stat(of)?;
                std::fs::read_dir(proc).ok()?.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()
            }
        };
        Some(all.into_iter().filter(|p| stat(*p).is_some_and(|(state, parent)| parent == of && state != "Z" && state != "X")).collect())
    };
    // At a prompt: a shell by name, given nothing to run.
    let prompt = |p: i32| {
        std::fs::read(proc.join(format!("{p}/cmdline"))).is_ok_and(|b| {
            let mut w = b.split(|c| *c == 0).filter(|w| !w.is_empty()).map(String::from_utf8_lossy);
            let name = w.next().unwrap_or_default().trim_start_matches('-').rsplit('/').next().unwrap_or_default().to_string();
            matches!(name.as_str(), "sh" | "bash" | "zsh" | "dash" | "fish" | "ksh") && w.all(|a| a.starts_with('-') && (a.starts_with("--") || !a.contains('c')))
        })
    };
    let mut at = pid;
    for _ in 0..4 {
        match children(at).as_deref() {
            Some([]) => return false,
            Some([one]) if prompt(*one) => at = *one,
            _ => return true,
        }
    }
    true
}

/// A line without its colours.
fn plain(b: &[u8], out: &mut Vec<u8>, trim: bool) {
    let start = out.len();
    let mut i = 0;
    while i < b.len() {
        if b[i] != 0x1b { out.push(b[i]); i += 1; continue }
        let Some(n) = b[i + 1..].iter().position(|c| *c != b'[' && (0x40..=0x7e).contains(c)) else { break };
        i += n + 2;
    }
    while trim && out.len() > start && out.last() == Some(&b' ') { out.pop(); }
}

/// tmux's rule: one word is a line for the shell, several are a program.
pub fn command(argv: Vec<String>, shell: Option<&String>) -> Vec<String> {
    let shell = shell.filter(|s| s.starts_with('/')).cloned().unwrap_or_else(|| "/bin/sh".into());
    match argv.as_slice() {
        [] => vec![format!("-{shell}")],
        [line] => vec![shell, "-c".into(), line.clone()],
        _ => argv,
    }
}

fn find(prog: &str, path: &str) -> String {
    if prog.contains('/') { return prog.into() }
    path.split(':').map(|d| format!("{d}/{prog}")).find(|p| std::path::Path::new(p).is_file()).unwrap_or_else(|| prog.into())
}

/// Until `fd` has something to read, or has ended. What comes after says which.
fn wait_to_read(fd: RawFd) {
    let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd, of this frame.
    while unsafe { libc::poll(&mut p, 1, -1) } < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {}
}

fn tty_name(master: RawFd) -> String {
    let mut b = [0u8; 128];
    // SAFETY: TIOCPTYGNAME and ptsname_r write a NUL-ended name of at most 128 bytes.
    #[cfg(target_os = "macos")]
    let ok = unsafe { libc::ioctl(master, libc::TIOCPTYGNAME as _, b.as_mut_ptr()) } == 0;
    #[cfg(not(target_os = "macos"))]
    let ok = unsafe { libc::ptsname_r(master, b.as_mut_ptr().cast(), b.len()) } == 0;
    if !ok { return String::new() }
    String::from_utf8_lossy(b.split(|c| *c == 0).next().unwrap_or(&[])).into_owned()
}

#[cfg(target_os = "macos")]
fn proc_name(pid: i32) -> String {
    let mut b = [0u8; 256];
    // SAFETY: proc_name writes at most the length given.
    let n = unsafe { libc::proc_name(pid, b.as_mut_ptr().cast(), b.len() as u32) };
    String::from_utf8_lossy(&b[..n.max(0) as usize]).into_owned()
}
#[cfg(target_os = "macos")]
fn proc_cwd(pid: i32) -> String {
    // SAFETY: fills a zeroed struct of the size given; the path is NUL-ended.
    unsafe {
        let mut i: libc::proc_vnodepathinfo = std::mem::zeroed();
        let n = std::mem::size_of_val(&i) as i32;
        if libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, (&mut i as *mut libc::proc_vnodepathinfo).cast(), n) != n { return String::new() }
        std::ffi::CStr::from_ptr(i.pvi_cdir.vip_path.as_ptr().cast()).to_string_lossy().into_owned()
    }
}
#[cfg(not(target_os = "macos"))]
fn proc_name(pid: i32) -> String { std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default().trim().into() }
#[cfg(not(target_os = "macos"))]
fn proc_cwd(pid: i32) -> String { std::fs::read_link(format!("/proc/{pid}/cwd")).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default() }

/// Lines of history a viewer is given to scroll through.
const VIEW_HISTORY: usize = 5000;

fn settle() {
    // SAFETY: a new session, so the caller's terminal cannot stop this one; a
    // closed viewer is an error return, not a signal; programs get the open-file
    // limit a login shell has here, not launchd's 256.
    unsafe {
        libc::setsid();
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::umask(0o077);
        let mut l: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) == 0 && l.rlim_cur < 65536 {
            l.rlim_cur = 65536.min(l.rlim_max);
            libc::setrlimit(libc::RLIMIT_NOFILE, &l);
        }
    }
}

fn here() -> String { std::env::current_exe().ok().and_then(|e| handover::build(&e)).unwrap_or_default() }

/// Be a terminal that another program was until now (`handover`).
pub fn take(live: Live) -> std::io::Result<()> {
    settle();
    let log = live.log.as_ref().map(Log::again).transpose().unwrap_or_else(|e| { crate::say(&format!("verdict=log_write_failed error={e}")); None });
    let state = State {
        parser: live.parser(), env: live.env.iter().cloned().collect(), size: live.screen.size(), child: live.child, dead: live.dead, ended: live.ended,
        log, pipe: None, viewers: vec![], version: live.version + 1, created: live.created, activity: live.activity, name: live.name.clone(),
        window: live.window.clone(), remain: live.remain, manual: live.manual, closing: false, respawning: false, recent: live.half.clone(),
    };
    for fd in [live.master, live.listener, live.asker].into_iter().chain(live.callers.iter().copied()).filter(|f| *f >= 0) { handover::keep(fd, false)?; }
    // SAFETY: these descriptors came with this process and belong to nothing else in it.
    let (listener, asker) = unsafe { (UnixListener::from_raw_fd(live.listener), (live.asker >= 0).then(|| UnixStream::from_raw_fd(live.asker))) };
    let h = Host::new(live.spec(), state, live.master, listener);
    crate::keep_log(&h.spec.dir, &live.name);
    if live.dead.is_none() { h.watch(); }
    h.clone().clock();
    let build = h.build.clone();
    if let Some(mut s) = asker {
        if let Err(e) = wire::send(&mut s, 0, build.as_bytes()) { crate::say(&format!("verdict=update_answer_lost error={e}")); }
        let h = h.clone();
        std::thread::spawn(move || h.serve(s));
    }
    for fd in live.callers {
        let h = h.clone();
        // SAFETY: as above.
        let s = unsafe { UnixStream::from_raw_fd(fd) };
        std::thread::spawn(move || h.serve(s));
    }
    h.accept();
    Ok(())
}

/// Be the terminal until its program ends. The socket exists before the program
/// starts, so a caller that sees one can send at once.
pub fn main(spec: Spec) -> std::io::Result<()> {
    settle();
    let (path, record) = (crate::socket(&spec.dir, &spec.name), crate::record(&spec.dir, &spec.name));
    if UnixStream::connect(&path).is_ok() { return Err(std::io::Error::other(format!("duplicate session: {}", spec.name))) }
    crate::remove(&path);
    let state = State {
        parser: vt100::Parser::new_with_callbacks(spec.rows, spec.cols, spec.history, Asks::default()),
        env: spec.env.iter().cloned().collect(), size: (spec.rows, spec.cols), child: 0, dead: None, ended: 0, log: None, pipe: None,
        viewers: vec![], version: 1, created: now(), activity: now(), name: spec.name.clone(), window: spec.name.clone(),
        remain: spec.remain, manual: false, closing: false, respawning: false, recent: vec![],
    };
    let argv = spec.argv.clone();
    let listener = UnixListener::bind(&path)?;
    let h = Host::new(spec, state, -1, listener);
    h.note(&record, &h.spec.name)?;
    crate::keep_log(&h.spec.dir, &h.spec.name);
    crate::remove(&h.spec.said);
    // Asleep until now: its text goes back, and the program starts under it.
    if let Ok(n) = Nap::load(&h.spec.dir, &h.spec.name) {
        let mut st = h.lock();
        let end = n.lines.iter().rposition(|l| !l.bytes.is_empty()).map_or(0, |i| i + 1);
        for l in &n.lines[..end] {
            st.parser.process(&l.bytes);
            if !l.wrapped || l.width < st.size.1 { st.parser.process(b"\r\n"); }
        }
        st.parser.process(b"\x1b[m");
        drop(st);
    }
    crate::remove(crate::nap::path(&h.spec.dir, &h.spec.name));
    if let Err(e) = h.spawn(&argv) { h.unlist(); return Err(e) }
    h.watch();
    h.clone().clock();
    h.accept();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn work_is_told_from_a_waiting_shell_with_and_without_the_kernels_list() {
        let d = std::env::temp_dir().join(format!("rmux-proc-{}", std::process::id()));
        let put = |p: i32, name: &str, state: &str, parent: i32, args: &[&str]| {
            std::fs::create_dir_all(d.join(p.to_string())).unwrap();
            std::fs::write(d.join(format!("{p}/stat")), format!("{p} ({name}) {state} {parent} 1 1 0 -1")).unwrap();
            std::fs::write(d.join(format!("{p}/cmdline")), args.join("\0") + "\0").unwrap();
        };
        let list = |p: i32, kids: &str| {
            std::fs::create_dir_all(d.join(format!("{p}/task/{p}"))).unwrap();
            std::fs::write(d.join(format!("{p}/task/{p}/children")), kids).unwrap();
        };
        std::fs::create_dir_all(d.join("self")).unwrap();
        put(10, "sh", "S", 1, &["/bin/sh", "-c", "/bin/sh"]);
        put(20, "odd ) name", "Z", 10, &["gone"]);
        assert!(!works_in(&d, 10), "a dead child is no work");
        put(21, "sh", "S", 10, &["/bin/sh"]);
        assert!(!works_in(&d, 10), "a shell at its prompt inside a shell");
        put(22, "sleep", "S", 21, &["sleep", "2"]);
        assert!(works_in(&d, 10), "a program under it");
        list(10, "20 21 ");
        list(21, "");
        assert!(!works_in(&d, 10), "the list is believed where there is one");
        put(21, "sh", "S", 10, &["/bin/sh", "build.sh"]);
        assert!(works_in(&d, 10), "a shell running a script is work");
        put(21, "bash", "S", 10, &["-bash", "-lc", "read x"]);
        assert!(works_in(&d, 10), "and one running a line");
        assert!(works_in(&d, 99), "what cannot be read is not called idle");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_wide_screen_fits_a_narrow_viewer_with_every_word() {
        let mut p = vt100::Parser::new_with_callbacks(12, 60, 100, Asks::default());
        p.process(format!("one two three four five six seven eight nine ten eleven\r\nshort\r\n{}\r\n\u{276f} hi", "\u{2500}".repeat(60)).as_bytes());
        let f = fitted(p.screen(), 10, 20);
        let text = f.contents();
        assert_eq!(text.replace('\n', ""), format!("one two three four five six seven eight nine ten elevenshort{}\u{276f} hi", "\u{2500}".repeat(20)), "{text}");
        assert_eq!(f.cursor_position(), (5, 4), "after what is being typed");
        // Fewer rows: the newest are the ones seen.
        assert!(fitted(p.screen(), 3, 20).contents().ends_with("\u{276f} hi"));
        // A wider viewer sees the same lines.
        assert_eq!(fitted(p.screen(), 20, 100).contents().lines().count(), 4);
    }
}
