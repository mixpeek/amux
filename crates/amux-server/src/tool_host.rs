//! Each worker's commands run in a macOS group (coalition) of their own.
//!
//! # Why this exists
//!
//! macOS schedules CPU by group first and by process second: everything one
//! launchd job started, however deep, shares one group's slice. Every worker
//! runs under one tmux server, so the whole fleet was one group. Measured
//! 2026-12-24 on a 28-core Mac Studio at load 170: 998 processes in that group,
//! about 65 of them runnable, 30 to 37% of the CPU idle, and a process that only
//! burns CPU got 0.08 of a core. The same process in a group of its own got 0.93
//! at nice 0, 5 and 15 alike. One script test took 555 s in the fleet's group
//! and 89 s outside it. Load per core, `nice` and the runaway rules cannot show
//! or fix this: the machine reads as full while a third of it waits.
//!
//! # What it does
//!
//! Claude Code runs each command through `CLAUDE_CODE_SHELL_PREFIX`, which a
//! worker's start sets to a small script ([`shim_text`]). The script sends the
//! worker's own commands to `amux-server-rs tool-run`; hooks and MCP servers run
//! as before. `tool-run` hands the command, its environment, folder and open
//! files to the worker's `tool-host`, a launchd job and so its own group, and
//! waits. Output is not relayed: the command writes to the files Claude opened.
//!
//! - The agent CLI, its terminal and tmux are untouched.
//! - A signal to `tool-run` reaches the command's process group. If `tool-run`
//!   is killed, its connection closes and the command's group is killed too, so
//!   stopping a command stops it.
//! - Anything that goes wrong before the command starts runs it directly, as
//!   before this existed, and says so (`verdict=tool_group_fallback`).
//! - The environment travels over a socket in a 0700 folder and is never written
//!   to disk.
//!
//! Settings, in the Scope tab (worker, group or global), read at every command:
//! `AMUX_WORKER_OWN_GROUP=0` turns it off; `AMUX_WORKER_PRIORITY` is `high`,
//! `normal` (default), `low` or `background`, and `AMUX_WORKER_PRIORITY_UNTIL`
//! ends it at an epoch second. The build and land lines read the same setting
//! through `scripts/worker_priority.py` (docs/design/worker-priority.md).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::{CString, OsString};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicI32, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const OWN_GROUP_KEY: &str = "AMUX_WORKER_OWN_GROUP";
pub const PRIORITY_KEY: &str = "AMUX_WORKER_PRIORITY";
/// Epoch second the priority in the same scope file ends.
pub const PRIORITY_UNTIL_KEY: &str = "AMUX_WORKER_PRIORITY_UNTIL";
/// The worker whose group a command joins. Its own name, not `AMUX_SESSION`:
/// an isolated worker has that one removed.
const OWNER_ENV: &str = "AMUX_TOOL_OWNER";
/// The amux home the worker belongs to, for the same reason.
const HOME_ENV: &str = "AMUX_TOOL_HOME";
/// Set inside a group, so a nested `claude -p` does not ask for another one.
const INSIDE_ENV: &str = "AMUX_TOOL_IN_GROUP";
pub(crate) const RUNNER: &str = "amux-tool-runner";
/// Raise this when [`Request`] or [`Reply`] changes: commands then start a new
/// host beside the old one, which finishes what it runs and ends when idle.
const PROTOCOL: u32 = 1;
/// A host with nothing to run for this long ends; the next command starts one.
const IDLE_EXIT: Duration = Duration::from_secs(20 * 60);
const START_WAIT: Duration = Duration::from_secs(4);
/// After a host failed to start, commands run directly for this long before the
/// next try, so a broken host costs one wait and not one per command.
const RETRY_AFTER: Duration = Duration::from_secs(300);
/// Bytes a socket path may hold (macOS `sun_path` is 104 with its NUL).
const SOCK_PATH_MAX: usize = 103;

// ---------------------------------------------------------------------------
// Priority
// ---------------------------------------------------------------------------

/// How a worker's commands compete for the CPU with everyone else's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    High,
    Normal,
    Low,
    Background,
}

impl Priority {
    /// None for a value that is not one of the four names.
    pub fn parse(v: &str) -> Option<Priority> {
        match v.trim().to_ascii_lowercase().as_str() {
            "high" => Some(Priority::High),
            "" | "normal" => Some(Priority::Normal),
            "low" => Some(Priority::Low),
            "background" => Some(Priority::Background),
            _ => None,
        }
    }

    /// Nice value of its commands; `normal` is the fleet's (`AMUX_WORKER_NICE`).
    pub fn nice(self, normal: i32) -> i32 {
        match self {
            Priority::High => 0,
            Priority::Normal => normal,
            Priority::Low => normal.max(10),
            Priority::Background => 15,
        }
    }

    /// `taskpolicy` arguments: `low` yields to normal work, `background` also
    /// keeps to the efficiency cores and slows its disk use.
    fn taskpolicy(self) -> &'static [&'static str] {
        match self {
            Priority::High | Priority::Normal => &[],
            Priority::Low => &["-c", "utility"],
            Priority::Background => &["-b"],
        }
    }
}

/// A worker's priority, the scope layer it comes from and when it ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrioritySetting {
    pub priority: Priority,
    /// `worker`, `group <name>`, `global`, or None when nothing sets it.
    pub from: Option<String>,
    /// Epoch second its layer stops applying, when it has one.
    pub until: Option<i64>,
}

/// `worker`'s priority at epoch second `at`. A layer whose
/// [`PRIORITY_UNTIL_KEY`] has passed reads as if it set nothing, and one that is
/// not a number has passed: a typo never leaves a worker raised for good. An
/// unknown priority is `normal`. scripts/worker_priority.py answers the same
/// cases (scripts/worker-priority-cases.json).
pub fn priority_setting(home: &Path, worker: &str, at: i64) -> PrioritySetting {
    use crate::environment::Layer;
    let unset = PrioritySetting { priority: Priority::Normal, from: None, until: None };
    if worker.is_empty() {
        return unset;
    }
    for (layer, file) in crate::environment::lane_files_in(home, worker) {
        let get = |k: &str| file.get(k).map(str::trim).filter(|v| !v.is_empty());
        let Some(value) = get(PRIORITY_KEY) else { continue };
        let until = get(PRIORITY_UNTIL_KEY).map(|v| v.parse::<i64>().unwrap_or(0));
        if until.is_some_and(|end| end <= at) {
            continue;
        }
        let from = match layer {
            Layer::Worker => "worker".to_string(),
            Layer::Group(g) => format!("group {g}"),
            _ => "global".to_string(),
        };
        return PrioritySetting { priority: Priority::parse(value).unwrap_or(Priority::Normal), from: Some(from), until };
    }
    unset
}

/// `worker`'s priority now, from its scope files. An unknown value is `normal`.
pub fn priority_of(home: &Path, worker: &str) -> Priority {
    priority_setting(home, worker, now()).priority
}

/// Why a worker's commands run outside its group, for the owner to read.
pub fn unreached_reason(home: &Path, worker: &str) -> &'static str {
    if !own_group_enabled(home, worker) {
        "Not reaching this worker: its own share of the CPU is turned off."
    } else if recently(&tools_dir(home).join(format!("{}.down", base(worker)))) {
        "Not reaching this worker yet. Its own share could not be started; amux tries again within 5 minutes."
    } else {
        "Not reaching this worker yet. It started before amux could give it its own share; restart it when it has a break."
    }
}

/// On unless a scope says 0, off, false or no.
pub fn own_group_enabled(home: &Path, worker: &str) -> bool {
    use crate::environment::{resolve_in, Scope};
    let v = resolve_in(home, Scope::Lane(worker), OWN_GROUP_KEY, None).map(|r| r.value.trim().to_ascii_lowercase());
    !matches!(v.as_deref(), Some("0" | "off" | "false" | "no"))
}

// ---------------------------------------------------------------------------
// What a worker's start sets
// ---------------------------------------------------------------------------

/// The `CLAUDE_CODE_SHELL_PREFIX` script. It gets the whole command as `$1`.
/// Only the agent's own commands (they begin by sourcing Claude's shell
/// snapshot) go to the group; a hook lives for milliseconds, and an MCP server
/// belongs to the CLI.
pub fn shim_text(exe: &Path) -> String {
    let exe = sh_quote(&exe.to_string_lossy());
    format!(
        "#!/bin/sh\n# Written by amux at worker start (crates/amux-server/src/tool_host.rs).\n\
         case \"$1\" in\n  *shell-snapshots/snapshot-*)\n    \
         [ -z \"${{{INSIDE_ENV}:-}}\" ] && [ -x {exe} ] && exec {exe} tool-run \"$1\"\n    \
         exec \"${{BASH:-/bin/bash}}\" -c \"$1\" ;;\nesac\nexec /bin/sh -c \"$1\"\n"
    )
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Shell exports for a worker's start, empty when it keeps the shared group.
/// macOS only: elsewhere the kernel already shares CPU per login or service.
pub fn start_exports(home: &Path, worker: &str) -> String {
    if !cfg!(target_os = "macos") || worker.is_empty() {
        return String::new();
    }
    if !own_group_enabled(home, worker) {
        tracing::info!(session = worker, measured = true, n_considered = 1, verdict = "tool_group_off",
            "AMUX_WORKER_OWN_GROUP turned this worker's own CPU group off");
        return format!("case \"${{CLAUDE_CODE_SHELL_PREFIX:-}}\" in */amux-tool-shell) unset CLAUDE_CODE_SHELL_PREFIX;; esac; unset {OWNER_ENV}; ");
    }
    let shim = match install(home) {
        Ok(shim) => shim,
        Err(error) => {
            tracing::warn!(session = worker, %error, verdict = "tool_group_shim_failed",
                "this worker's commands stay in the fleet's CPU group: its command wrapper could not be written");
            return String::new();
        }
    };
    tracing::info!(session = worker, measured = true, n_considered = 1, verdict = "tool_group_enabled",
        "this worker's commands will run in a CPU group of their own");
    // A wrapper some scope set for its own reasons stays.
    format!("case \"${{CLAUDE_CODE_SHELL_PREFIX:-}}\" in \"\"|*/amux-tool-shell) export CLAUDE_CODE_SHELL_PREFIX={};; esac; \
             export {OWNER_ENV}={} {HOME_ENV}={}; unset {INSIDE_ENV}; ",
        sh_quote(&shim.to_string_lossy()), sh_quote(worker), sh_quote(&home.to_string_lossy()))
}

/// Write the program and the wrapper under `home`/bin, when they are not current.
/// The server does this at boot too: safe-cargo.sh, `amux land` and the pre-push
/// hook use the program for workers that started before it existed.
pub fn install(home: &Path) -> std::io::Result<PathBuf> {
    let shim = home.join("bin").join("amux-tool-shell");
    let runner = install_program(home)?;
    install_shim(&shim, &shim_text(&runner))?;
    Ok(shim)
}

/// The program alone: worker terminals run it too (`rmux.rs`).
pub fn install_program(home: &Path) -> std::io::Result<PathBuf> {
    let runner = home.join("bin").join(RUNNER);
    let exe = std::env::current_exe()?;
    if is_test_build_for_real_home(&exe, home) {
        tracing::warn!(verdict = "tool_runner_test_build_refused", exe = %exe.display(), runner = %runner.display(),
            measured = true, n_considered = 1,
            "a cargo build would have replaced the fleet's command runner; it was left as it was");
        return Ok(runner);
    }
    install_runner(&exe, &runner)?;
    // Terminals and tool hosts are what macOS holds a worker's permissions
    // against. Run from Amux.app, they are shown as "Amux" (mac_app.rs).
    Ok(crate::mac_app::program_for(home, &runner).unwrap_or(runner))
}

/// Whether `exe` is a cargo build output (tests run from `target/<profile>/deps`)
/// and `home` is the real `~/.amux`. On 2026-12-25 at 18:58 a test copied itself
/// over the real runner, and every worker command printed "running 0 tests"
/// instead of running. A test's temporary home is still written.
fn is_test_build_for_real_home(exe: &Path, home: &Path) -> bool {
    let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    exe.components().any(|c| c.as_os_str() == "deps")
        && std::env::var_os("HOME").is_some_and(|h| same(&Path::new(&h).join(".amux"), home))
}

/// The program commands and hosts run: this server's own binary, copied, under a
/// name of its own. A copy, because the server's path is replaced by every deploy
/// and by a rollback, and a server from before this file existed would take
/// `tool-run` for a request to serve and start a second server per command. The
/// copy keeps the signature, which is what macOS ties folder access to.
fn install_runner(exe: &Path, runner: &Path) -> std::io::Result<()> {
    let key = |p: &Path| std::fs::metadata(p).and_then(|m| Ok((m.len(), m.modified()?)));
    let want = key(exe)?;
    if key(runner).is_ok_and(|have| have == want) {
        return Ok(());
    }
    let dir = runner.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    // Copied to a name that does not exist yet: only then does macOS share the
    // blocks (clonefile). Onto a temp file made first, every scratch server wrote
    // the whole program again, 0.2 to 0.5 GB each, dozens an hour (2026-12-25).
    let hold = tempfile::Builder::new().prefix(".amux-tool-runner").tempdir_in(dir)?;
    let tmp = hold.path().join(RUNNER);
    std::fs::copy(exe, &tmp)?;
    std::fs::File::options().write(true).open(&tmp)?.set_modified(want.1)?;
    std::fs::rename(&tmp, runner)
}

/// Whether `comm` (a path or a name, as `ps` prints it) is a tool host or a
/// `tool-run`: amux's own, so no census calls it a worker's runaway tool.
pub fn is_runner(comm: &str) -> bool {
    comm.rsplit('/').next() == Some(RUNNER)
}

/// Rename into place: a running shell may be reading the old one.
fn install_shim(path: &Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::read_to_string(path).is_ok_and(|t| t == text) {
        return Ok(());
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut f = tempfile::Builder::new().prefix(".amux-tool-shell").tempfile_in(dir)?;
    f.write_all(text.as_bytes())?;
    f.as_file().set_permissions(std::fs::Permissions::from_mode(0o755))?;
    f.persist(path).map_err(|e| e.error)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Files: ~/.amux/run/tools/<worker>.{sock,pid,plist,log}
// ---------------------------------------------------------------------------

fn tools_dir(home: &Path) -> PathBuf {
    home.join("run").join("tools")
}

/// A file stem and launchd label part. A socket path holds 103 bytes on macOS,
/// so a long name is cut and told apart by a hash of the whole.
fn stem(worker: &str) -> String {
    let clean: String = worker.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    if clean == worker && clean.len() <= 32 {
        return clean;
    }
    let h = worker.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
    format!("{}-{:08x}", &clean[..clean.len().min(22)], h as u32)
}

/// One worker's files and job, per protocol version.
fn base(worker: &str) -> String {
    format!("{}.{PROTOCOL}", stem(worker))
}

fn label(worker: &str) -> String {
    format!("io.amux.tools.{}", base(worker))
}

/// Live hosts as pid -> worker, for the process census: a command's ancestry
/// ends at its host, not at the worker's pane. `alive` says whether a pid still
/// runs this program, so a file left by a crash names nobody.
pub fn host_pids(home: &Path, alive: impl Fn(u32) -> bool) -> HashMap<u32, String> {
    let Ok(rd) = std::fs::read_dir(tools_dir(home)) else { return HashMap::new() };
    rd.flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "pid"))
        .filter_map(|e| {
            let text = std::fs::read_to_string(e.path()).ok()?;
            let (pid, worker) = text.trim().split_once(' ')?;
            let pid = pid.parse().ok()?;
            alive(pid).then(|| (pid, worker.to_string()))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Wire format: one message each way
// ---------------------------------------------------------------------------

/// Everything the command needs. Bytes, since an environment value or a path
/// need not be UTF-8.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Request {
    argv: Vec<Vec<u8>>,
    cwd: Vec<u8>,
    env: Vec<(Vec<u8>, Vec<u8>)>,
    umask: u32,
    nofile: u64,
    nice: i32,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
enum Reply {
    Started(i32),
    /// The command never ran; the caller may run it itself.
    Refused(String),
    Exited(i32),
    Signaled(i32),
}

fn send_reply(mut s: &UnixStream, r: &Reply) -> std::io::Result<()> {
    let mut b = serde_json::to_vec(r)?;
    b.push(b'\n');
    s.write_all(&b)
}

/// Tell the caller; one that has gone needs no answer, and the host's log says so.
fn reply(s: &UnixStream, r: &Reply) {
    if let Err(e) = send_reply(s, r) {
        host_log("tool_host_reply", &e);
    }
}

/// A line in the host's own log (launchd's stderr file, ~/.amux/run/tools).
fn host_log(verdict: &str, error: &std::io::Error) {
    eprintln!("{} tool-host verdict={verdict} error={error}", now());
}

/// Remove a file that may already be gone.
fn remove(p: &Path) {
    if let Err(e) = std::fs::remove_file(p) {
        if e.kind() != std::io::ErrorKind::NotFound {
            host_log("tool_host_remove", &e);
        }
    }
}

/// Send the request length, its bytes and fds 0, 1 and 2.
fn send_request(s: &UnixStream, req: &Request, fds: [RawFd; 3]) -> std::io::Result<()> {
    let body = serde_json::to_vec(req)?;
    let len = (body.len() as u32).to_le_bytes();
    let mut iov = libc::iovec { iov_base: len.as_ptr() as *mut _, iov_len: len.len() };
    let mut ctl = [0u64; 8];
    // SAFETY: `msg` points at buffers that outlive the call; the control buffer
    // is larger than CMSG_SPACE for three fds and aligned for a cmsghdr.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = ctl.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(12) as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(12) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(c), 12);
        if libc::sendmsg(s.as_raw_fd(), &msg, 0) != 4 {
            return Err(std::io::Error::last_os_error());
        }
    }
    (&*s).write_all(&body)
}

fn recv_request(s: &UnixStream) -> std::io::Result<(Request, [OwnedFd; 3])> {
    let bad = |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, m.to_string());
    let mut len = [0u8; 4];
    let mut iov = libc::iovec { iov_base: len.as_mut_ptr().cast(), iov_len: 4 };
    let mut ctl = [0u64; 8];
    let mut fds = Vec::new();
    // SAFETY: as in send_request; every fd found is taken into an OwnedFd at
    // once, so none leaks on an error path.
    let n = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = ctl.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&ctl) as _;
        let n = libc::recvmsg(s.as_raw_fd(), &mut msg, 0);
        let mut c = if n > 0 { libc::CMSG_FIRSTHDR(&msg) } else { std::ptr::null_mut() };
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let count = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / 4;
                for i in 0..count {
                    let fd = std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<RawFd>().add(i));
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    fds.push(OwnedFd::from_raw_fd(fd));
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
        n
    };
    let fds: [OwnedFd; 3] = fds.try_into().map_err(|_| bad("expected three open files"))?;
    if n != 4 {
        return Err(bad("short length"));
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > 16 << 20 {
        return Err(bad("request over 16 MB"));
    }
    let mut body = vec![0; len];
    (&*s).read_exact(&mut body)?;
    Ok((serde_json::from_slice(&body)?, fds))
}

/// Only this account may ask: the folder is 0700, and the kernel names the peer.
fn same_user(s: &UnixStream) -> bool {
    #[cfg(target_os = "macos")]
    {
        let (mut uid, mut gid) = (u32::MAX, u32::MAX);
        // SAFETY: getpeereid writes two integers; geteuid reads one.
        unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) == 0 && uid == libc::geteuid() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        s.as_raw_fd() >= 0 // the folder's 0700 mode is the check here
    }
}

// ---------------------------------------------------------------------------
// The host
// ---------------------------------------------------------------------------

/// Serve one connection: start the command, pass signals on, report its end.
fn serve(s: UnixStream) {
    let (req, [i, o, e]) = match recv_request(&s) {
        Ok(v) if same_user(&s) => v,
        Ok(_) => return,
        Err(error) => {
            return reply(&s, &Reply::Refused(error.to_string()));
        }
    };
    let Some((prog, args)) = req.argv.split_first() else {
        return reply(&s, &Reply::Refused("no command".into()));
    };
    let os = |b: &Vec<u8>| OsString::from_vec(b.clone());
    let mut cmd = Command::new(os(prog));
    cmd.args(args.iter().map(os)).env_clear().envs(req.env.iter().map(|(k, v)| (os(k), os(v)))).env(INSIDE_ENV, "1");
    cmd.current_dir(os(&req.cwd)).stdin(i).stdout(o).stderr(e);
    let (mask, nofile, nice) = (req.umask, req.nofile, req.nice);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            libc::setsid();
            libc::umask(mask as libc::mode_t);
            libc::setpriority(libc::PRIO_PROCESS, 0, nice);
            let mut lim: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 {
                lim.rlim_cur = (nofile as libc::rlim_t).min(lim.rlim_max);
                libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
            }
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(error) => {
            return reply(&s, &Reply::Refused(error.to_string()));
        }
    };
    drop(cmd); // its copies of the three files, so a reader sees the end when the command ends
    let pid = child.id() as i32;
    reply(&s, &Reply::Started(pid));
    // Zero once the command is reaped: its id may then belong to another process.
    let live = Arc::new(Mutex::new(pid));
    let kill = |live: &Mutex<i32>, sig: i32| {
        let p = live.lock().unwrap_or_else(|e| e.into_inner());
        if *p > 0 {
            // SAFETY: signals the process group this host created.
            unsafe { libc::kill(-*p, sig) };
        }
    };
    if let Ok(mut from) = s.try_clone() {
        let live = live.clone();
        std::thread::spawn(move || {
            let mut b = [0u8; 1];
            loop {
                match from.read(&mut b) {
                    Ok(1) => kill(&live, b[0] as i32),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    // The caller is gone. Claude kills a command by killing what it started.
                    _ => return kill(&live, libc::SIGKILL),
                }
            }
        });
    }
    // Wait without reaping, so the id stays ours until `live` says it ended.
    // SAFETY: waitid fills a zeroed siginfo for a child of this process.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        while libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT) != 0
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
        {}
    }
    *live.lock().unwrap_or_else(|e| e.into_inner()) = 0;
    let end = match child.wait() {
        Ok(st) => st.signal().map(Reply::Signaled).unwrap_or(Reply::Exited(st.code().unwrap_or(1))),
        Err(_) => Reply::Exited(1),
    };
    reply(&s, &end);
    // Ends the reader thread's wait; a caller that already left has closed it.
    if let Err(e) = s.shutdown(std::net::Shutdown::Both) {
        host_log("tool_host_close", &e);
    }
}

fn host_main(home: &Path, worker: &str) -> i32 {
    let dir = tools_dir(home);
    let sock = dir.join(format!("{}.sock", base(worker)));
    let pidfile = dir.join(format!("{}.pid", base(worker)));
    if UnixStream::connect(&sock).is_ok() {
        return 0; // another host already serves this worker
    }
    remove(&sock);
    let listener = match UnixListener::bind(&sock) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("tool-host verdict=tool_host_bind_failed worker={worker} error={e}");
            return 1;
        }
    };
    if let Err(e) = std::fs::write(&pidfile, format!("{} {worker}\n", std::process::id())) {
        // Without it the commands still run; the census cannot name whose they are.
        host_log("tool_host_pidfile", &e);
    }
    eprintln!("{} tool-host verdict=tool_host_started worker={worker} pid={}", now(), std::process::id());
    let running = Arc::new(AtomicUsize::new(0));
    let last = Arc::new(AtomicI64::new(now()));
    {
        let (running, last, sock, pidfile, worker) = (running.clone(), last.clone(), sock.clone(), pidfile.clone(), worker.to_string());
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(30));
            if running.load(Ordering::SeqCst) == 0 && now() - last.load(Ordering::SeqCst) >= IDLE_EXIT.as_secs() as i64 {
                // The socket goes first, so a command arriving now starts a new host.
                remove(&sock);
                remove(&pidfile);
                eprintln!("{} tool-host verdict=tool_host_idle_exit worker={worker}", now());
                std::process::exit(0);
            }
        });
    }
    for s in listener.incoming().flatten() {
        running.fetch_add(1, Ordering::SeqCst);
        let (running, last) = (running.clone(), last.clone());
        std::thread::spawn(move || {
            serve(s);
            last.store(now(), Ordering::SeqCst);
            running.fetch_sub(1, Ordering::SeqCst);
        });
    }
    0
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

// ---------------------------------------------------------------------------
// The client
// ---------------------------------------------------------------------------

/// The launchd job of one worker's host. `Interactive` asks launchd for no
/// throttling; `AbandonProcessGroup` leaves a `nohup ... &` running when an idle
/// host ends, as it is left running today.
fn plist(exe: &Path, home: &Path, worker: &str) -> String {
    let x = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let log = tools_dir(home).join(format!("{}.log", base(worker)));
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\n\
         <key>Label</key><string>{}</string>\n\
         <key>ProgramArguments</key><array><string>{}</string><string>tool-host</string><string>{}</string><string>{}</string></array>\n\
         <key>RunAtLoad</key><true/>\n<key>ProcessType</key><string>Interactive</string>\n\
         <key>AbandonProcessGroup</key><true/>\n\
         <key>StandardErrorPath</key><string>{}</string>\n</dict></plist>\n",
        label(worker), x(&exe.to_string_lossy()), x(worker), x(&home.to_string_lossy()), x(&log.to_string_lossy()))
}

fn launchctl(args: &[&str]) -> bool {
    Command::new("/bin/launchctl").args(args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success())
}

/// Connect to the worker's host, starting it when none answers.
fn connect(home: &Path, worker: &str) -> Result<UnixStream, String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let dir = tools_dir(home);
    let sock = dir.join(format!("{}.sock", base(worker)));
    if sock.as_os_str().len() > SOCK_PATH_MAX {
        return Err(format!("the socket path is over {SOCK_PATH_MAX} bytes: {}", sock.display()));
    }
    if let Ok(s) = UnixStream::connect(&sock) {
        return Ok(s);
    }
    let down = dir.join(format!("{}.down", base(worker)));
    if recently(&down) {
        return Err(format!("its host failed to start in the last {} s", RETRY_AFTER.as_secs()));
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).map_err(|e| e.to_string())?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    // One starter at a time: two commands sent together both find no host.
    let lock = std::fs::File::create(dir.join(format!("{}.lock", base(worker)))).map_err(|e| e.to_string())?;
    // SAFETY: flock on a file this function owns; released when it closes.
    unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) };
    if let Ok(s) = UnixStream::connect(&sock) {
        return Ok(s);
    }
    if recently(&down) {
        return Err("its host failed to start for the command before this one".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let file = dir.join(format!("{}.plist", base(worker)));
    std::fs::write(&file, plist(&exe, home, worker)).map_err(|e| e.to_string())?;
    // SAFETY: reads this process's user id.
    let domain = format!("gui/{}", unsafe { libc::getuid() });
    // An ended host stays loaded with the binary path it had; load it afresh.
    launchctl(&["bootout", &format!("{domain}/{}", label(worker))]);
    let t = Instant::now();
    let mut loaded = launchctl(&["bootstrap", &domain, &file.to_string_lossy()]);
    while t.elapsed() < START_WAIT {
        if let Ok(s) = UnixStream::connect(&sock) {
            remove(&down);
            return Ok(s);
        }
        std::thread::sleep(Duration::from_millis(20));
        if !loaded {
            // bootout finishes in its own time; until then bootstrap is refused.
            loaded = launchctl(&["bootstrap", &domain, &file.to_string_lossy()]);
        }
    }
    let marked = std::fs::write(&down, "").map_or_else(|e| format!("; not remembered: {e}"), |()| String::new());
    Err(format!("no tool host answered within {} s (loaded: {loaded}){marked}", START_WAIT.as_secs()))
}

fn recently(marker: &Path) -> bool {
    std::fs::metadata(marker).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e < RETRY_AFTER))
}

static SIGNAL_TO: AtomicI32 = AtomicI32::new(-1);

extern "C" fn pass_signal(sig: libc::c_int) {
    let fd = SIGNAL_TO.load(Ordering::SeqCst);
    let b = sig as u8;
    // SAFETY: write(2) is async-signal-safe; the socket lives as long as the process.
    unsafe { libc::write(fd, (&b as *const u8).cast(), 1) };
}

/// Run `argv` in the worker's group and return how it ended. Err means it never
/// started, so the caller may run it here.
fn run_in_group(home: &Path, worker: &str, argv: Vec<Vec<u8>>, nice: i32) -> Result<Reply, String> {
    let s = connect(home, worker)?;
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    // SAFETY: umask has no failure mode; the first call reads, the second restores.
    let umask = unsafe { let m = libc::umask(0o022); libc::umask(m); m };
    // SAFETY: getrlimit fills a zeroed struct.
    let nofile = unsafe { let mut l: libc::rlimit = std::mem::zeroed(); libc::getrlimit(libc::RLIMIT_NOFILE, &mut l); l.rlim_cur };
    let req = Request {
        argv,
        cwd: cwd.as_os_str().as_bytes().to_vec(),
        env: with_cpu_budget(std::env::vars_os(), crate::api::session_verbs::worker_cpu_budget(home, worker))
            .map(|(k, v)| (k.into_vec(), v.into_vec())).collect(),
        umask: umask as u32,
        nofile,
        nice,
    };
    SIGNAL_TO.store(s.as_raw_fd(), Ordering::SeqCst);
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT, libc::SIGUSR1, libc::SIGUSR2] {
        // SAFETY: installs a handler that only calls write(2).
        unsafe { libc::signal(sig, pass_signal as *const () as libc::sighandler_t) };
    }
    send_request(&s, &req, [0, 1, 2]).map_err(|e| e.to_string())?;
    // Hold nothing of the caller's open: the command has its own copies, and a
    // reader waiting for the end of the output must not wait for this process.
    let mut lines = std::io::BufRead::lines(std::io::BufReader::new(&s));
    let mut started = false;
    loop {
        match lines.next() {
            Some(Ok(l)) => match serde_json::from_str::<Reply>(&l) {
                Ok(Reply::Started(_)) => started = true,
                Ok(Reply::Refused(why)) if !started => return Err(why),
                Ok(r) => return Ok(r),
                Err(e) if !started => return Err(e.to_string()),
                Err(_) => return Ok(Reply::Exited(1)),
            },
            // The host died under a running command: it may have done anything, so
            // it is not run twice.
            _ if started => {
                eprintln!("amux: the helper running this command ended before it did (verdict=tool_host_lost)");
                return Ok(Reply::Exited(1));
            }
            _ => return Err("the tool host closed the connection".into()),
        }
    }
}

/// Tools size themselves to numbers set when the worker started. When its CPU
/// setting changed since, the ones still at the old number follow it; one the
/// worker chose itself stays.
fn with_cpu_budget(env: impl Iterator<Item = (OsString, OsString)>, now: Option<u32>) -> impl Iterator<Item = (OsString, OsString)> {
    let applied = std::env::var_os("AMUX_WORKER_CPUS_APPLIED");
    retune(env, applied, now.map(|n| OsString::from(n.to_string())))
}

fn retune(env: impl Iterator<Item = (OsString, OsString)>, applied: Option<OsString>, now: Option<OsString>) -> impl Iterator<Item = (OsString, OsString)> {
    env.filter_map(move |(k, v)| {
        let ours = applied.as_ref() == Some(&v) && k.to_str().is_some_and(|k| crate::api::session_verbs::WORKER_CPU_KNOBS.contains(&k));
        if ours { now.clone().map(|n| (k, n)) } else { Some((k, v)) }
    })
}

fn stopped_file(home: &Path, worker: &str) -> PathBuf {
    tools_dir(home).join(format!("{}.stopped", stem(worker)))
}

/// Leave the reason a worker's command is about to be stopped, for the command's
/// own output: a bare "Killed" sends the agent looking for a crash.
pub fn note_stopped(home: &Path, worker: &str, why: &str) {
    let wrote = std::fs::create_dir_all(tools_dir(home)).and_then(|()| std::fs::write(stopped_file(home, worker), why));
    if let Err(error) = wrote {
        tracing::warn!(session = worker, %error, verdict = "tool_stop_reason_unwritten", "the stopped command will not say why it was stopped");
    }
}

fn why_stopped(home: &Path, worker: &str) -> Option<String> {
    let p = stopped_file(home, worker);
    let fresh = std::fs::metadata(&p).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e < Duration::from_secs(90)));
    fresh.then(|| std::fs::read_to_string(&p).ok()).flatten()
}

fn shell_for(command: &str) -> &'static str {
    if command.contains("shell-snapshots/snapshot-zsh") { "/bin/zsh" } else { "/bin/bash" }
}

fn exec_here(argv: &[Vec<u8>]) -> i32 {
    let c: Vec<CString> = argv.iter().filter_map(|a| CString::new(a.clone()).ok()).collect();
    let mut p: Vec<*const libc::c_char> = c.iter().map(|a| a.as_ptr()).collect();
    p.push(std::ptr::null());
    // SAFETY: a null-terminated array of C strings that outlive the call.
    unsafe { libc::execv(p[0], p.as_ptr()) };
    eprintln!("amux: could not run the shell: {}", std::io::Error::last_os_error());
    127
}

fn client_main(argv: Vec<Vec<u8>>) -> i32 {
    let home = std::env::var_os(HOME_ENV).map(PathBuf::from).unwrap_or_else(crate::config::amux_home);
    // A worker started before its own group existed has no owner variable; the
    // scripts that ask for a group (safe-cargo.sh, amux land, pre-push) still can.
    let worker = [OWNER_ENV, "AMUX_STATUS_WORKER", "AMUX_SESSION", "AMUX_WORKER"].iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty())).unwrap_or_default();
    if worker.is_empty() || std::env::var_os(INSIDE_ENV).is_some() || !cfg!(target_os = "macos") || !own_group_enabled(&home, &worker) {
        return exec_here(&argv);
    }
    let prio = priority_of(&home, &worker);
    let normal = std::env::var("AMUX_WORKER_NICE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(5);
    let mut full: Vec<Vec<u8>> = Vec::new();
    if !prio.taskpolicy().is_empty() {
        full.push(b"/usr/sbin/taskpolicy".to_vec());
        full.extend(prio.taskpolicy().iter().map(|a| a.as_bytes().to_vec()));
    }
    full.extend(argv.iter().cloned());
    let ended = run_in_group(&home, &worker, full, prio.nice(normal));
    let killed = |c: i32| c == libc::SIGTERM || c == libc::SIGKILL;
    // A shell reports a child killed by a signal as 128 plus its number.
    if matches!(&ended, Ok(Reply::Signaled(s)) if killed(*s)) || matches!(&ended, Ok(Reply::Exited(c)) if killed(*c - 128)) {
        if let Some(why) = why_stopped(&home, &worker) {
            eprintln!("amux: {why}");
        }
    }
    match ended {
        Ok(Reply::Signaled(sig)) => {
            // End the way the command ended, so the caller reads the same status.
            // SAFETY: restores the default action and signals this process.
            unsafe {
                libc::signal(sig, libc::SIG_DFL);
                libc::kill(libc::getpid(), sig);
            }
            128 + sig
        }
        Ok(Reply::Exited(c)) => c,
        Ok(_) => 1,
        Err(why) => {
            note_fallback(&home, &worker, &why);
            exec_here(&argv)
        }
    }
}

/// Said in a file, not on stderr: the command's output belongs to the agent.
fn note_fallback(home: &Path, worker: &str, why: &str) {
    let p = tools_dir(home).join("fallback.log");
    let rotate = std::fs::metadata(&p).is_ok_and(|m| m.len() > 1 << 20);
    let rotated = if rotate { std::fs::rename(&p, p.with_extension("log.1")) } else { Ok(()) };
    let wrote = rotated.and_then(|()| std::fs::OpenOptions::new().create(true).append(true).open(p))
        .and_then(|mut f| writeln!(f, "{} verdict=tool_group_fallback worker={worker} why={why}", now()));
    if let (Err(e), true) = (wrote, std::env::var_os("AMUX_TOOL_DEBUG").is_some()) {
        eprintln!("amux: tool group fallback ({why}) not logged: {e}");
    }
}

/// `tool-run <command>`: run one shell command in the worker's group.
/// `tool-run --exec PROG ARGS...`: the same for a program and its arguments.
/// `tool-host <worker> <home>`: the group itself. None for any other arguments.
pub fn main_if_called() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    match args.next()?.to_str()? {
        "tool-run" => {
            let rest: Vec<OsString> = args.collect();
            let argv: Vec<Vec<u8>> = match rest.split_first() {
                Some((f, prog)) if f == "--exec" && !prog.is_empty() => prog.iter().map(|a| a.as_bytes().to_vec()).collect(),
                Some((c, [])) => {
                    vec![shell_for(&c.to_string_lossy()).into(), b"-c".to_vec(), c.as_bytes().to_vec()]
                }
                _ => {
                    eprintln!("usage: tool-run <command> | tool-run --exec PROG ARGS...");
                    return Some(2);
                }
            };
            Some(client_main(argv))
        }
        "tool-host" => {
            let (worker, home) = (args.next()?.into_string().ok()?, PathBuf::from(args.next()?));
            Some(host_main(&home, &worker))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_test_build_never_replaces_the_real_runner() {
        let real = Path::new(&std::env::var_os("HOME").unwrap()).join(".amux");
        let test_build = Path::new("/w/target/debug/deps/amux_server-0123abcd");
        assert!(super::is_test_build_for_real_home(test_build, &real));
        assert!(super::is_test_build_for_real_home(&std::env::current_exe().unwrap(), &real),
            "this very test program is one");
        let d = tempfile::tempdir().unwrap();
        assert!(!super::is_test_build_for_real_home(test_build, d.path()), "a test's own home is written");
        assert!(!super::is_test_build_for_real_home(Path::new("/Users/x/.local/bin/amux-server-rs"), &real),
            "the deployed server still installs it");
    }

    use super::*;
    use std::io::Seek;

    fn req(argv: &[&str], cwd: &Path) -> Request {
        Request {
            argv: argv.iter().map(|a| a.as_bytes().to_vec()).collect(),
            cwd: cwd.as_os_str().as_bytes().to_vec(),
            env: vec![(b"PATH".to_vec(), b"/usr/bin:/bin".to_vec()), (b"ODD".to_vec(), vec![b'a', 0xff, b'b'])],
            umask: 0o077,
            nofile: 512,
            nice: test_nice(),
        }
    }

    /// Above whatever this run started at: a gate runs its tests at nice 10, and
    /// a process cannot be started above its parent's priority.
    fn test_nice() -> i32 {
        // SAFETY: reads this process's own priority.
        (unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) } + 3).min(19)
    }

    /// Run one request through `serve` over a socket pair, as the host does.
    fn through(r: &Request, out: &std::fs::File) -> (UnixStream, std::thread::JoinHandle<()>) {
        let (a, b) = UnixStream::pair().unwrap();
        let null = std::fs::File::open("/dev/null").unwrap();
        let t = std::thread::spawn(move || serve(b));
        send_request(&a, r, [null.as_raw_fd(), out.as_raw_fd(), out.as_raw_fd()]).unwrap();
        (a, t)
    }

    fn replies(s: &UnixStream) -> Vec<Reply> {
        std::io::BufRead::lines(std::io::BufReader::new(s)).map_while(Result::ok).map(|l| serde_json::from_str(&l).unwrap()).collect()
    }

    fn text(mut f: std::fs::File) -> Vec<u8> {
        let mut b = Vec::new();
        f.rewind().unwrap();
        f.read_to_end(&mut b).unwrap();
        b
    }

    #[test]
    fn a_command_gets_the_callers_folder_environment_limits_and_exit_status() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path().canonicalize().unwrap();
        let out = tempfile::tempfile().unwrap();
        let r = req(&["/bin/bash", "-c", "pwd -P; umask; ulimit -n; ps -o nice= -p $$ | tr -d ' '; printf %s \"$ODD\" | od -An -tx1 | tr -d ' \\n'; echo; echo in=$AMUX_TOOL_IN_GROUP; exit 41"], &cwd);
        let (a, t) = through(&r, &out);
        let got = replies(&a);
        t.join().unwrap();
        assert!(matches!(got[0], Reply::Started(p) if p > 0), "{got:?}");
        assert_eq!(got[1], Reply::Exited(41));
        let said = String::from_utf8(text(out)).unwrap();
        assert_eq!(said.lines().collect::<Vec<_>>(), vec![cwd.to_str().unwrap(), "0077", "512", &test_nice().to_string(), "61ff62", "in=1"]);
    }

    #[test]
    fn a_signal_reaches_the_command_and_its_children_and_is_reported() {
        let out = tempfile::tempfile().unwrap();
        let r = req(&["/bin/bash", "-c", "sleep 60 & wait"], Path::new("/"));
        let (a, t) = through(&r, &out);
        std::thread::sleep(Duration::from_millis(300));
        (&a).write_all(&[libc::SIGTERM as u8]).unwrap();
        let started = Instant::now();
        assert_eq!(replies(&a).last(), Some(&Reply::Signaled(libc::SIGTERM)));
        t.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_caller_that_dies_takes_its_whole_command_with_it() {
        let d = tempfile::tempdir().unwrap();
        let out = tempfile::tempfile().unwrap();
        let r = req(&["/bin/bash", "-c", "sleep 60 & echo $! > child; wait"], d.path());
        let (a, t) = through(&r, &out);
        let child = d.path().join("child");
        let until = Instant::now() + Duration::from_secs(20);
        while std::fs::read_to_string(&child).map_or(true, |s| s.trim().is_empty()) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        let pid: i32 = std::fs::read_to_string(&child).unwrap().trim().parse().unwrap();
        drop(a);
        t.join().unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        // SAFETY: signal 0 only asks whether the process exists.
        while unsafe { libc::kill(pid, 0) } == 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "the command's child outlived a killed caller");
    }

    #[test]
    fn a_process_left_in_the_background_survives_its_command() {
        let d = tempfile::tempdir().unwrap();
        let out = tempfile::tempfile().unwrap();
        let r = req(&["/bin/bash", "-c", "sleep 60 >/dev/null 2>&1 & echo $!"], d.path());
        let (a, t) = through(&r, &out);
        assert_eq!(replies(&a).last(), Some(&Reply::Exited(0)));
        t.join().unwrap();
        let pid: i32 = String::from_utf8(text(out)).unwrap().trim().parse().unwrap();
        // SAFETY: asks about, then ends, the process this test started.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        unsafe { libc::kill(pid, libc::SIGKILL) };
        assert!(alive, "a command's `&` process must keep running, as it does without a group");
    }

    #[test]
    fn a_command_that_cannot_start_is_refused_so_the_caller_runs_it() {
        let out = tempfile::tempfile().unwrap();
        let (a, t) = through(&req(&["/nonexistent/program"], Path::new("/")), &out);
        assert!(matches!(replies(&a).as_slice(), [Reply::Refused(_)]));
        t.join().unwrap();
    }

    #[test]
    fn the_wrapper_sends_only_the_agents_own_commands_to_the_group() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("amux 'x");
        install_shim(&exe, "#!/bin/sh\necho \"group:$2\"\n").unwrap();
        let shim = d.path().join("shim");
        install_shim(&shim, &shim_text(&exe)).unwrap();
        let run = |c: &str, inside: bool| {
            let mut k = Command::new(&shim);
            k.arg(c).env_remove(INSIDE_ENV);
            if inside {
                k.env(INSIDE_ENV, "1");
            }
            let o = k.output().unwrap();
            assert!(o.stderr.is_empty(), "{}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8(o.stdout).unwrap().trim().to_string()
        };
        let tool = "true /x/shell-snapshots/snapshot-bash-1.sh; echo ran";
        assert_eq!(run(tool, false), format!("group:{tool}"));
        assert_eq!(run(tool, true), "ran", "a nested agent is already in the group");
        assert_eq!(run("echo hook", false), "hook", "a hook runs where it always did");
        std::fs::remove_file(&exe).unwrap();
        assert_eq!(run(tool, false), "ran", "no program: the command still runs");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_start_sets_the_wrapper_keeps_a_scopes_own_and_clears_it_when_off() {
        let d = tempfile::tempdir().unwrap();
        let after = |exports: &str, before: &str| {
            let o = Command::new("/bin/bash").args(["-c", &format!("{exports} echo \"$CLAUDE_CODE_SHELL_PREFIX|${{{OWNER_ENV}:-}}\"")])
                .env("CLAUDE_CODE_SHELL_PREFIX", before).output().unwrap();
            String::from_utf8(o.stdout).unwrap().trim().to_string()
        };
        let on = start_exports(d.path(), "w");
        let shim = d.path().join("bin/amux-tool-shell").to_string_lossy().into_owned();
        assert_eq!(after(&on, ""), format!("{shim}|w"));
        let runner = d.path().join("bin").join(RUNNER);
        let me = std::env::current_exe().unwrap();
        assert_eq!(std::fs::metadata(&runner).unwrap().len(), std::fs::metadata(&me).unwrap().len());
        assert!(std::fs::read_to_string(&shim).unwrap().contains(runner.to_str().unwrap()), "the wrapper runs the copy, never the server's own path");
        assert!(is_runner(runner.to_str().unwrap()) && !is_runner("amux-server-rs"));
        assert_eq!(after(&on, "/opt/audit"), "/opt/audit|w");
        std::fs::write(d.path().join("amux.env"), "AMUX_WORKER_OWN_GROUP=0\n").unwrap();
        let off = start_exports(d.path(), "w");
        assert_eq!(after(&off, &shim), "|");
        assert_eq!(after(&off, "/opt/audit"), "/opt/audit|");
    }

    #[test]
    fn settings_are_read_from_the_workers_scope_and_a_bad_value_is_normal() {
        let d = tempfile::tempdir().unwrap();
        let h = d.path();
        assert!(own_group_enabled(h, "w"));
        assert_eq!(priority_of(h, "w"), Priority::Normal);
        std::fs::write(h.join("amux.env"), "AMUX_WORKER_PRIORITY=low\n").unwrap();
        assert_eq!(priority_of(h, "w"), Priority::Low);
        std::fs::create_dir_all(h.join("sessions")).unwrap();
        std::fs::write(h.join("sessions/w.env"), "AMUX_WORKER_PRIORITY=high\nAMUX_WORKER_OWN_GROUP=0\n").unwrap();
        assert_eq!(priority_of(h, "w"), Priority::High, "the worker's own value wins");
        assert!(!own_group_enabled(h, "w"));
        assert!(own_group_enabled(h, "other"));
        std::fs::write(h.join("amux.env"), "AMUX_WORKER_PRIORITY=warp\n").unwrap();
        assert_eq!(priority_of(h, "other"), Priority::Normal);
        assert_eq!([Priority::High, Priority::Normal, Priority::Low, Priority::Background].map(|p| p.nice(5)), [0, 5, 10, 15]);
    }

    /// The cases scripts/worker_priority.py answers too, at a fixed clock.
    #[test]
    fn a_priority_ends_when_its_time_passes_and_every_reader_agrees() {
        let t: serde_json::Value = serde_json::from_str(include_str!("../../../scripts/worker-priority-cases.json")).unwrap();
        let at = t["now"].as_i64().unwrap();
        let cases = t["cases"].as_array().unwrap();
        assert!(cases.len() > 5, "the case table was not read");
        for c in cases {
            let d = tempfile::tempdir().unwrap();
            for (rel, text) in c["files"].as_object().unwrap() {
                let p = d.path().join(rel);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, text.as_str().unwrap()).unwrap();
            }
            let got = priority_setting(d.path(), "w", at);
            assert_eq!(serde_json::json!([got.priority, got.from, got.until]), c["want"], "{}", c["name"]);
        }
    }

    #[test]
    fn a_changed_cpu_setting_reaches_the_next_command_but_not_a_number_the_worker_chose() {
        let env = || [("CARGO_BUILD_JOBS", "7"), ("RUST_TEST_THREADS", "2"), ("RAYON_NUM_THREADS", "7"), ("LINES", "7")]
            .map(|(k, v)| (OsString::from(k), OsString::from(v))).into_iter();
        let show = |i: &mut dyn Iterator<Item = (OsString, OsString)>| i.map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy())).collect::<Vec<_>>().join(" ");
        assert_eq!(show(&mut retune(env(), Some("7".into()), Some("3".into()))), "CARGO_BUILD_JOBS=3 RUST_TEST_THREADS=2 RAYON_NUM_THREADS=3 LINES=7");
        assert_eq!(show(&mut retune(env(), Some("7".into()), None)), "RUST_TEST_THREADS=2 LINES=7", "off removes the cap");
        assert_eq!(show(&mut retune(env(), None, Some("3".into()))), show(&mut env()), "a worker from before this keeps its numbers");
    }

    #[test]
    fn the_reason_a_command_was_stopped_is_read_while_it_is_fresh() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(why_stopped(d.path(), "w"), None);
        note_stopped(d.path(), "w", "over its limit");
        assert_eq!(why_stopped(d.path(), "w").as_deref(), Some("over its limit"));
        assert_eq!(why_stopped(d.path(), "other"), None);
    }

    #[test]
    fn a_long_or_odd_name_still_fits_a_socket_path_and_stays_distinct() {
        assert_eq!(stem("amux-cloud"), "amux-cloud");
        let (a, b) = (stem(&"a".repeat(80)), stem(&format!("{}b", "a".repeat(79))));
        assert!(a.len() <= 32 && a != b, "{a} {b}");
        assert_ne!(stem("a b"), stem("a.b"));
        assert!(!stem("../x/é").contains(['/', '.']));
    }

    #[test]
    fn a_host_that_will_not_start_is_not_waited_for_again() {
        let d = tempfile::tempdir().unwrap();
        let t = tools_dir(d.path());
        std::fs::create_dir_all(&t).unwrap();
        std::fs::write(t.join(format!("{}.down", base("w"))), "").unwrap();
        let began = Instant::now();
        assert!(connect(d.path(), "w").unwrap_err().contains("failed to start"));
        assert!(connect(&d.path().join("x".repeat(100)), "w").unwrap_err().contains("over 103 bytes"));
        assert!(began.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn the_census_reads_live_hosts_only() {
        let d = tempfile::tempdir().unwrap();
        let t = tools_dir(d.path());
        std::fs::create_dir_all(&t).unwrap();
        std::fs::write(t.join("a.pid"), "10 worker-a\n").unwrap();
        std::fs::write(t.join("b.pid"), "11 worker-b\n").unwrap();
        std::fs::write(t.join("c.pid"), "junk").unwrap();
        let got = host_pids(d.path(), |p| p == 10);
        assert_eq!(got, HashMap::from([(10, "worker-a".to_string())]));
        assert!(host_pids(Path::new("/nonexistent"), |_| true).is_empty());
    }

    /// Bytes a file holds that no other file shares.
    #[cfg(target_os = "macos")]
    fn own_bytes(p: &Path) -> i64 {
        let c = CString::new(p.as_os_str().as_bytes()).unwrap();
        let mut a: libc::attrlist = unsafe { std::mem::zeroed() };
        a.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
        a.forkattr = 0x8; // ATTR_CMNEXT_PRIVATESIZE
        let mut b = [0u8; 12];
        // SAFETY: the buffer holds the length word and the one i64 asked for.
        let rc = unsafe { libc::getattrlist(c.as_ptr(), (&raw mut a).cast(), b.as_mut_ptr().cast(), b.len(), 0x20) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        i64::from_ne_bytes(b[4..12].try_into().unwrap())
    }

    /// Every scratch server installs one: 0.5 GB each was the Mac's largest writer.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_runner_shares_its_blocks_with_the_server_binary() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("amux-server-rs");
        std::fs::write(&exe, (0..8u32 << 20).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect::<Vec<_>>()).unwrap();
        std::fs::File::open(&exe).unwrap().sync_all().unwrap();
        let runner = d.path().join("bin").join(RUNNER);
        install_runner(&exe, &runner).unwrap();
        assert_eq!(std::fs::read(&runner).unwrap(), std::fs::read(&exe).unwrap());
        assert!(own_bytes(&runner) < 1 << 20, "the copy holds {} bytes of its own", own_bytes(&runner));
        std::fs::write(&exe, b"a newer build").unwrap();
        install_runner(&exe, &runner).unwrap();
        assert_eq!(std::fs::read(&runner).unwrap(), b"a newer build", "and a new build replaces it");
        assert_eq!(std::fs::read_dir(d.path().join("bin")).unwrap().count(), 1, "nothing is left beside it");
    }
}
