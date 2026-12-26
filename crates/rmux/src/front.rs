//! `tmux`, as amux and its scripts call it, answered by the terminals here.
//!
//! Every caller in amux (the server, the CLI, the watchdog, tests) speaks tmux's
//! command line, so this is the one place that maps it: which terminal, which
//! folder of terminals, and what starts a new one. [`run`] is the same thing
//! without a process, for the server.
use crate::{call, host, names, nap::Nap, socket, target, valid_name, wire};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const VERSION: &str = concat!("rmux-", env!("CARGO_PKG_VERSION"));
const ANSWER: Duration = Duration::from_secs(10);

/// What a spawned command would give: exit code, stdout, stderr.
pub struct Out { pub code: u8, pub out: Vec<u8>, pub err: Vec<u8> }

fn good(out: impl Into<Vec<u8>>) -> Out { Out { code: 0, out: out.into(), err: vec![] } }
fn fail(err: impl std::fmt::Display) -> Out { Out { code: 1, out: vec![], err: format!("{err}\n").into_bytes() } }

pub type Env = BTreeMap<String, String>;

/// The folder a command line and its environment name. `-S`/`-L`, `$TMUX_TMPDIR`
/// and `$RMUX_DIR` are separate sets of terminals, as they are separate
/// servers for tmux; none of them is the fleet, `~/.amux/run/rmux`.
pub fn folder(sock: Option<&str>, label: Option<&str>, env: &Env) -> PathBuf {
    short(asked(sock, label, env))
}

/// The folder as it was named, before [`short`].
fn asked(sock: Option<&str>, label: Option<&str>, env: &Env) -> PathBuf {
    let get = |k: &str| env.get(k).filter(|v| !v.is_empty());
    // Where tmux puts the socket of a label, so that a label, `$TMUX_TMPDIR` and the
    // socket's own path name one set, whichever of them each command uses.
    let named = |t: &str, l: &str| PathBuf::from(format!("{}/tmux-{}/{l}.rmux", t.trim_end_matches('/'), uid()));
    match (sock, label, get("RMUX_DIR"), get("TMUX_TMPDIR")) {
        (Some(s), ..) => {
            let dir = PathBuf::from(format!("{}.rmux", s.strip_prefix("/private").filter(|s| s.starts_with("/tmp/")).unwrap_or(s)));
            // `$TMUX` in a terminal here is `<its folder>/tmux`.
            let ours = |p: &&Path| *p == fleet(env) || p.extension().is_some_and(|x| x == "rmux") || p.starts_with(format!("/tmp/rmux-{}", uid())) || get("RMUX_DIR").is_some_and(|d| *p == Path::new(d));
            match s.strip_suffix("/tmux").map(Path::new).filter(ours) {
                Some(p) => p.to_path_buf(),
                None if dir == named("/tmp", "default") => home_folder(env),
                None => dir,
            }
        }
        (_, Some(l), _, t) => named(t.map_or("/tmp", |t| t), l),
        (_, _, Some(d), _) => PathBuf::from(d),
        (_, _, _, Some(t)) => named(t, "default"),
        _ => home_folder(env),
    }
}

/// Room for the longest name under the 103 bytes a socket path may have.
fn short(d: PathBuf) -> PathBuf {
    if d.as_os_str().len() > 55 { PathBuf::from(format!("/tmp/rmux-{}/{:016x}", uid(), crate::hash(&d.to_string_lossy()))) } else { d }
}

/// amux's own folder: `$AMUX_HOME`, else `~/.amux`.
pub(crate) fn home(env: &Env) -> PathBuf {
    env.get("AMUX_HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env.get("HOME").map_or("/", |h| h)).join(".amux"))
}

fn home_folder(env: &Env) -> PathBuf {
    home(env).join("run").join("rmux")
}

pub fn fleet(env: &Env) -> PathBuf {
    short(home_folder(env))
}

/// This account's shell, as tmux finds it when `SHELL` is not set (a service, a container).
/// /bin/sh instead put a shell in a shell on Linux: dash does not replace itself with the
/// last command, so ending "the program" ended the shell its terminal should fall back to.
fn login_shell() -> String {
    let mut b = [0 as libc::c_char; 4096];
    // SAFETY: getpwuid_r fills the struct and the buffer it points into, both of this frame.
    unsafe {
        let (mut p, mut found): (libc::passwd, *mut libc::passwd) = (std::mem::zeroed(), std::ptr::null_mut());
        if libc::getpwuid_r(uid(), &mut p, b.as_mut_ptr(), b.len(), &mut found) == 0 && !found.is_null() && !p.pw_shell.is_null() {
            let s = std::ffi::CStr::from_ptr(p.pw_shell).to_string_lossy();
            if s.starts_with('/') && Path::new(&*s).is_file() { return s.into_owned() }
        }
    }
    "/bin/sh".into()
}

fn uid() -> u32 {
    // SAFETY: reads this process's user id.
    unsafe { libc::getuid() }
}

pub fn environment() -> Env {
    std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect()
}

/// `log_pipe_command` in the server writes this line; the terminal then keeps the
/// log itself: `amux-log MAX RAW FLUSH_MS 'PATH'`.
pub fn log_request(cmd: &str) -> Option<(String, u64, bool, u64)> {
    let mut f = cmd.strip_prefix("amux-log ")?.splitn(4, ' ');
    let (max, raw, flush) = (f.next()?.parse().ok()?, f.next()? == "1", f.next()?.parse().ok()?);
    let p = f.next()?.trim();
    let p = p.strip_prefix('\'').and_then(|p| p.strip_suffix('\'')).map_or_else(|| p.to_string(), |p| p.replace("'\\''", "'"));
    Some((p, max, raw, flush))
}

/// Unique prefixes and aliases, as tmux takes them.
fn verb(v: &str) -> Option<&'static str> {
    const ALL: &[&str] = &["attach-session", "capture-pane", "clear-history", "delete-buffer", "detach-client", "display-message", "has-session",
        "kill-pane", "kill-server", "kill-session", "kill-window", "list-clients", "list-panes", "list-sessions", "list-windows", "load-buffer",
        "new-session", "paste-buffer", "pipe-pane", "refresh-client", "rename-session", "rename-window", "resize-window", "respawn-pane",
        "run-shell", "select-pane", "select-window", "send-keys", "set-buffer", "set-environment", "set-option", "set-window-option",
        "show-buffer", "show-environment", "show-options", "sleep-session", "start-server", "update-host"];
    const SHORT: &[(&str, &str)] = &[("a", "attach-session"), ("attach", "attach-session"), ("at", "attach-session"), ("new", "new-session"), ("ls", "list-sessions"),
        ("lsp", "list-panes"), ("lsw", "list-windows"), ("lsc", "list-clients"), ("has", "has-session"), ("send", "send-keys"), ("capturep", "capture-pane"),
        ("display", "display-message"), ("set", "set-option"), ("setw", "set-window-option"), ("show", "show-options"), ("setenv", "set-environment"),
        ("showenv", "show-environment"), ("detach", "detach-client"), ("rename", "rename-session"), ("renamew", "rename-window"), ("resizew", "resize-window"),
        ("respawnp", "respawn-pane"), ("pipep", "pipe-pane"), ("killp", "kill-pane"), ("killw", "kill-window"), ("run", "run-shell"), ("start", "start-server"),
        ("loadb", "load-buffer"), ("setb", "set-buffer"), ("pasteb", "paste-buffer"), ("deleteb", "delete-buffer"), ("showb", "show-buffer"), ("clearhist", "clear-history")];
    if let Some(x) = ALL.iter().find(|x| **x == v) { return Some(x) }
    if let Some(x) = SHORT.iter().find(|x| x.0 == v) { return Some(x.1) }
    let mut m = ALL.iter().filter(|x| x.starts_with(v));
    match (m.next(), m.next()) { (Some(x), None) => Some(x), _ => None }
}

struct Parsed { sock: Option<String>, label: Option<String>, rest: Vec<String> }

/// tmux's own options, before the command.
fn globals(args: &[String]) -> Result<Parsed, Out> {
    let mut p = Parsed { sock: None, label: None, rest: vec![] };
    let mut i = 0;
    while let Some(a) = args.get(i) {
        let next = || args.get(i + 1).cloned().unwrap_or_default();
        match a.as_str() {
            "-V" => return Err(good(format!("tmux 3.6 ({VERSION})\n"))),
            "-S" => { p.sock = Some(next()); i += 1 }
            "-L" => { p.label = Some(next()); i += 1 }
            "-f" | "-c" | "-T" => i += 1,
            _ if a.starts_with("-S") => p.sock = Some(a[2..].into()),
            _ if a.starts_with("-L") => p.label = Some(a[2..].into()),
            _ if a.starts_with('-') => {}
            _ => break,
        }
        i += 1;
    }
    p.rest = args[i.min(args.len())..].to_vec();
    Ok(p)
}

/// `-x value` anywhere before the free words.
fn flag(a: &[String], f: &str) -> Option<String> {
    let i = a.iter().position(|x| x.starts_with(f) && !x.starts_with("--"))?;
    if a[i].len() > f.len() { Some(a[i][f.len()..].to_string()) } else { a.get(i + 1).cloned() }
}

/// The tmux server that ran the fleet before this, while it still has workers.
/// Each moves here when it next starts; then this finds nothing to ask.
pub mod old {
    use super::*;

    /// `RMUX_OLD_SOCKET` names another server, for a test of the move.
    fn sock() -> String {
        std::env::var("RMUX_OLD_SOCKET").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| format!("/tmp/tmux-{}/default", uid()))
    }

    /// tmux itself, when it is installed and its server answers.
    pub fn tmux() -> Option<&'static str> {
        UnixStream::connect(sock()).ok()?;
        ["/opt/homebrew/bin/tmux", "/usr/local/bin/tmux", "/usr/bin/tmux"].into_iter().find(|p| Path::new(p).is_file())
    }

    pub fn ask(bin: &str, a: &[String], input: Option<Vec<u8>>) -> Out {
        let mut c = Command::new(bin);
        c.args(["-N", "-S", &sock()]).args(a).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        for k in ["TMUX", "TMUX_PANE", "TMUX_TMPDIR"] { c.env_remove(k); }
        let done = c.spawn().and_then(|mut p| {
            if let (Some(mut i), Some(b)) = (p.stdin.take(), input) { let _ = i.write_all(&b); }
            p.wait_with_output()
        });
        match done { Ok(o) => Out { code: o.status.code().unwrap_or(1) as u8, out: o.stdout, err: o.stderr }, Err(e) => fail(e) }
    }

    /// Names of the terminals still there.
    pub fn names(bin: &str) -> Vec<String> {
        let o = ask(bin, &["list-sessions".into(), "-F".into(), "#{session_name}".into()], None);
        String::from_utf8_lossy(&o.out).lines().map(str::to_string).collect()
    }

    /// Bring a terminal whose program has ended over from tmux: its text becomes a
    /// sleeping terminal here, and the next start goes on under it. The caller has
    /// established that nothing runs in it. False when it was not there, or could
    /// not be read; it is then left where it is.
    pub fn adopt(dir: &Path, name: &str) -> bool {
        let Some(bin) = tmux().filter(|b| has(b, name)) else { return false };
        let pane = format!("={name}:");
        let look = ask(bin, &["display-message".into(), "-p".into(), "-t".into(), pane.clone(), "#{pane_width} #{pane_height} #{session_created} #{pane_current_path}".into()], None);
        let text = ask(bin, &["capture-pane".into(), "-p".into(), "-e".into(), "-J".into(), "-S".into(), "-".into(), "-t".into(), pane], None);
        let said = String::from_utf8_lossy(&look.out).into_owned();
        let mut f = said.trim().splitn(4, ' ');
        let (Some(cols), Some(rows), Some(created), cwd) = (f.next().and_then(|v| v.parse().ok()).filter(|v: &u16| *v > 0), f.next().and_then(|v| v.parse().ok()).filter(|v: &u16| *v > 0),
            f.next().and_then(|v| v.parse().ok()), f.next().unwrap_or("/")) else { return false };
        if text.code != 0 { return false }
        let nap = host::nap_of(name, cwd, rows, cols, created, &text.out);
        if private_dir(dir, &home_folder(&environment())).and_then(|()| nap.save(dir)).is_err() { return false }
        ask(bin, &["kill-session".into(), "-t".into(), format!("={name}")], None).code == 0
    }

    /// Whether tmux has this terminal.
    pub fn has(bin: &str, name: &str) -> bool { ask(bin, &["has-session".into(), "-t".into(), format!("={name}")], None).code == 0 }
}

/// Everything but `attach-session`, which needs a person's terminal.
pub fn run(args: &[String], env: &Env, input: &mut dyn FnMut() -> Vec<u8>) -> Out {
    let p = match globals(args) { Ok(p) => p, Err(o) => return o };
    let dir = folder(p.sock.as_deref(), p.label.as_deref(), env);
    let said = asked(p.sock.as_deref(), p.label.as_deref(), env);
    let is_fleet = dir == fleet(env);
    // A terminal still in tmux is answered by tmux, the whole line at once.
    let bridge = if is_fleet { old::tmux() } else { None };
    if let (Some(bin), Some(first)) = (bridge, p.rest.first()) {
        let named = p.rest.split(|a| a == ";").find_map(|c| flag(c, "-t")).map(|t| target(&t).to_string());
        let v = verb(first).unwrap_or("");
        if named.is_some_and(|n| v != "new-session" && UnixStream::connect(socket(&dir, &n)).is_err() && old::has(bin, &n)) {
            if v == "paste-buffer" {
                // The text was loaded here; tmux gets it with the command.
                let b = flag(&p.rest, "-b").unwrap_or_else(|| "default".into());
                if let Ok(t) = std::fs::read(dir.join(format!("{b}.buf"))) {
                    let o = old::ask(bin, &["load-buffer".into(), "-b".into(), b, "-".into()], Some(t));
                    if o.code != 0 { return o }
                }
            }
            return old::ask(bin, &p.rest, None);
        }
        let every = p.rest.iter().any(|x| x == "-a") || !p.rest.iter().any(|x| x.starts_with("-t"));
        if every && matches!(v, "list-sessions" | "list-panes" | "list-windows") {
            let theirs = old::ask(bin, &p.rest, None);
            let mut ours = single(&dir, &said, is_fleet, &p.rest, env, input);
            if theirs.code == 0 { ours.out.extend(theirs.out); if ours.code != 0 { ours.code = 0; ours.err.clear(); } }
            return ours;
        }
    }
    let mut all = good("");
    // A chain that starts a terminal and then sets it up names the terminal in
    // each part, so the parts are independent commands in order.
    for one in p.rest.split(|a| a == ";") {
        if one.is_empty() { continue }
        let o = single(&dir, &said, is_fleet, one, env, input);
        all.out.extend(o.out);
        all.err.extend(o.err);
        if o.code != 0 { all.code = o.code; return all }
    }
    all
}

fn single(dir: &Path, said: &Path, is_fleet: bool, a: &[String], env: &Env, input: &mut dyn FnMut() -> Vec<u8>) -> Out {
    let Some(v) = verb(&a[0]) else { return fail(format!("unknown command: {}", a[0])) };
    let rest = &a[1..];
    // tmux takes `=name` alone for a session and wants `=name:` for its pane, and
    // refuses the first where the second is meant. Callers were written to that.
    if let Some(bare) = flag(rest, "-t").filter(|t| t.starts_with('=') && !t.contains(':')) {
        if matches!(v, "capture-pane" | "send-keys" | "pipe-pane" | "paste-buffer" | "respawn-pane" | "clear-history") { return fail(format!("can't find pane: {bare}")) }
        if v == "set-option" { return fail(format!("no such session: {bare}")) }
    }
    let t = flag(rest, "-t").map(|t| crate::resolve(dir, &t));
    let every = |f: &str| -> Out {
        let (tx, rx) = std::sync::mpsc::channel();
        let all = names(dir);
        if all.is_empty() { return fail(format!("no server running on {}", dir.display())) }
        // Asked together: one that does not answer costs its own wait, not a queue.
        std::thread::scope(|s| for (i, n) in all.iter().enumerate() {
            let tx = tx.clone();
            s.spawn(move || {
                let got = call(dir, n, &["display-message", "-p", f], Duration::from_secs(2));
                let line = match got {
                    Ok((0, b)) => { remember(dir, n, f, &b); Some(b) }
                    Err(e) if slow(&e) => {
                        // Running and only slow. Left out, it reads as stopped to whoever asked.
                        let b = if f == "#{session_name}" { Some(format!("{n}\n").into_bytes()) } else { remembered(dir, n, f) };
                        crate::say!("rmux: {n} did not answer in time verdict={}", if b.is_some() { "listed_from_last_answer" } else { "left_out_of_list" });
                        b
                    }
                    _ => { crate::say!("rmux: {n} did not answer"); None }
                };
                if tx.send((i, line)).is_err() { crate::say!("rmux: nobody waits for {n}"); }
            });
        });
        drop(tx);
        let mut got: Vec<_> = rx.iter().collect();
        got.sort_by_key(|x| x.0);
        good(got.into_iter().filter_map(|x| x.1).flatten().collect::<Vec<u8>>())
    };
    match v {
        "new-session" => return create(dir, said, rest, env),
        "start-server" => return good(""),
        "kill-server" => {
            if is_fleet && env.get("RMUX_CLOSE_FLEET").map(String::as_str) != Some("1") { return refuse(env, "kill-server") }
            for n in names(dir) { end(dir, &n); }
            return good("");
        }
        "kill-session" if rest.iter().any(|x| x == "-a") => {
            if is_fleet { return refuse(env, "kill-session -a") }
            for n in names(dir).into_iter().filter(|n| Some(n) != t.as_ref()) { end(dir, &n); }
            return good("");
        }
        "list-sessions" => return every(&flag(rest, "-F").unwrap_or_else(|| "#{session_name}: 1 windows (created #{session_created})".into())),
        "list-panes" | "list-windows" if t.is_none() || rest.iter().any(|x| x == "-a") => {
            return every(&flag(rest, "-F").unwrap_or_else(|| "#{session_name}:0.0: [#{pane_width}x#{pane_height}] #{pane_pid}".into()));
        }
        "display-message" if t.is_none() => {
            // No terminal named: the one this runs in. Never a guess.
            let own = env.get("TMUX_PANE").map(|p| crate::resolve(dir, p)).filter(|n| socket(dir, n).exists());
            let f = rest.iter().rfind(|x| !x.starts_with('-')).cloned().unwrap_or_default();
            return match own {
                Some(n) => ask(dir, &n, a),
                // There is no server; a caller that asks for its pid only wants to know one answers.
                None if f == "#{pid}" => good(format!("{}\n", std::process::id())),
                None => good(f.replace("#{socket_path}", &said.to_string_lossy()).replace("#{version}", VERSION) + "\n"),
            };
        }
        "run-shell" => return run_shell(dir, said, rest, env),
        "update-host" => {
            let Some(t) = t else { return fail("usage: update-host -t NAME") };
            return match program().and_then(|p| crate::update(dir, &t, &p)) { Ok((0, b)) => good([b, b"\n".to_vec()].concat()), Ok((_, b)) => fail(String::from_utf8_lossy(&b)), Err(e) => fail(e) };
        }
        "set-option" | "set-window-option" if rest.iter().any(|x| x.starts_with("-g") || x == "-s") => return set_default(dir, said, rest),
        "show-options" => return good(defaults(dir).iter().map(|(k, v)| format!("{k} {v}\n")).collect::<String>()),
        "set-buffer" | "load-buffer" | "delete-buffer" | "show-buffer" | "paste-buffer" => return buffer(dir, said, v, rest, t, input),
        _ => {}
    }
    let Some(t) = t.or_else(|| env.get("TMUX_PANE").map(|p| crate::resolve(dir, p))) else { return fail("no current target") };
    let mut a: Vec<String> = a.iter().map(|x| x.replace("#{socket_path}", &said.to_string_lossy())).collect();
    a[0] = v.to_string();
    if !socket(dir, &t).exists() { if let Ok(n) = Nap::load(dir, &t) { return asleep(dir, said, n, &a, env) } }
    ask(dir, &t, &a)
}

/// A terminal asleep is not in any list, because nothing runs. It can be read, renamed
/// and thrown away; a key typed into it wakes it with a shell where it was.
fn asleep(dir: &Path, said: &Path, n: Nap, a: &[String], env: &Env) -> Out {
    let file = crate::nap::path(dir, &n.name);
    let has = |f: char| a[1..].iter().any(|x| x.starts_with('-') && !x.starts_with("--") && x[1..].contains(f) && x.parse::<i64>().is_err());
    match a[0].as_str() {
        "capture-pane" => {
            let at = |f: &str, dash: i64, none: i64| flag(&a[1..], f).map_or(none, |v| if v == "-" { dash } else { v.parse().unwrap_or(none) });
            good(host::capture(&n.lines, n.history, at("-S", i64::MIN, 0), at("-E", i64::MAX, i64::MAX), has('e'), has('J')))
        }
        "sleep-session" => good(""),
        "kill-session" => { crate::remove(file); good("") }
        "clear-history" => {
            let screen = n.lines[n.history..].to_vec();
            match (Nap { lines: screen, history: 0, ..n }).save(dir) { Ok(()) => good(""), Err(e) => fail(e) }
        }
        "rename-session" => {
            let to = a.last().cloned().unwrap_or_default();
            if !valid_name(&to) || socket(dir, &to).exists() { return fail(format!("duplicate or invalid session: {to}")) }
            match (Nap { name: to, ..n }).save(dir) { Ok(()) => { crate::remove(file); good("") } Err(e) => fail(e) }
        }
        "send-keys" | "respawn-pane" => {
            let o = create(dir, said, &["-d".into(), "-s".into(), n.name.clone(), "-c".into(), n.cwd.clone(), "-x".into(), n.cols.to_string(), "-y".into(), n.rows.to_string()], env);
            if o.code != 0 { return o }
            std::thread::sleep(Duration::from_millis(300));
            // A shell profile may leave for a folder of its own; the terminal was here.
            let back = format!("cd '{}'", n.cwd.replace('\'', "'\\''"));
            let o = ask(dir, &n.name, &["send-keys".into(), "-t".into(), n.name.clone(), back, "Enter".into()]);
            if o.code != 0 { return o }
            ask(dir, &n.name, a)
        }
        _ => fail(format!("can't find session: {}", n.name)),
    }
}

/// Connected, and no answer in time: the terminal is there, and slow or stopped.
fn slow(e: &std::io::Error) -> bool { matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) }

type Said = std::collections::HashMap<(PathBuf, String, String), (std::time::Instant, i32, Vec<u8>)>;
/// What each terminal last said in a list, for the times it is too slow to say it again.
static SAID: std::sync::Mutex<Option<Said>> = std::sync::Mutex::new(None);
const SAID_FOR: Duration = Duration::from_secs(120);

fn remember(dir: &Path, name: &str, f: &str, line: &[u8]) {
    let Some(pid) = crate::pid(dir, name) else { return };
    let mut g = SAID.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(Said::new);
    if m.len() > 4000 { m.retain(|_, v| v.0.elapsed() < SAID_FOR); }
    m.insert((dir.into(), name.into(), f.into()), (std::time::Instant::now(), pid, line.to_vec()));
}

/// Only of the same process: a terminal started again under the name has said nothing yet.
fn remembered(dir: &Path, name: &str, f: &str) -> Option<Vec<u8>> {
    let pid = crate::pid(dir, name)?;
    let g = SAID.lock().unwrap_or_else(|e| e.into_inner());
    let (at, of, line) = g.as_ref()?.get(&(dir.to_path_buf(), name.to_string(), f.to_string()))?;
    (*of == pid && at.elapsed() < SAID_FOR).then(|| line.clone())
}

fn ask(dir: &Path, name: &str, a: &[String]) -> Out {
    let args: Vec<&str> = a.iter().map(String::as_str).collect();
    match call(dir, name, &args, ANSWER) {
        Ok((0, b)) => good(b),
        Ok((c, b)) => Out { code: c, out: vec![], err: [&b[..], b"\n"].concat() },
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => fail(format!("can't find session: {name}")),
        // It took the connection, so it exists, which is all this asks.
        Err(e) if a[0] == "has-session" && slow(&e) => good(""),
        Err(e) => fail(format!("{name} did not answer: {e}")),
    }
}

/// End one terminal of several. One that does not answer is named, and the rest still end.
fn end(dir: &Path, n: &str) {
    if let Err(e) = call(dir, n, &["kill-session"], ANSWER) { crate::say!("rmux verdict=terminal_not_ended terminal={n} error={e}"); }
}

/// The fleet is every worker. No command line ends it.
fn refuse(env: &Env, what: &str) -> Out {
    let home = env.get("AMUX_HOME").cloned().unwrap_or_else(|| format!("{}/.amux", env.get("HOME").map_or("", |h| h)));
    let who = env.get("AMUX_SESSION").or(env.get("AMUX_ISOLATED_WORKER")).map_or("unknown", |s| s);
    let line = format!("session={who} verdict=fleet_kill_refused cmd={what}\n");
    let wrote = std::fs::create_dir_all(format!("{home}/logs"))
        .and_then(|()| std::fs::OpenOptions::new().create(true).append(true).open(format!("{home}/logs/tmux-fleet-shim.log")))
        .and_then(|mut f| f.write_all(line.as_bytes()));
    if let Err(e) = wrote { crate::say!("rmux verdict=refusal_not_logged error={e}"); }
    Out { code: 64, out: vec![], err: format!("amux: refused `tmux {what}`. It would stop every worker.\nName your own set of terminals instead: tmux -L <name> {what}\n").into_bytes() }
}

/// Text on its way to a terminal: `load-buffer -b B FILE`, then `paste-buffer -b B`.
fn buffer(dir: &Path, said: &Path, v: &str, rest: &[String], t: Option<String>, input: &mut dyn FnMut() -> Vec<u8>) -> Out {
    let b = flag(rest, "-b").unwrap_or_else(|| "default".into());
    if !b.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) { return fail("bad buffer name") }
    let file = dir.join(format!("{b}.buf"));
    // The words that are not flags or the values of -b and -t.
    let mut free = vec![];
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() { "-b" | "-t" | "-s" => i += 1, "--" => { free.extend(rest[i + 1..].iter().cloned()); break } x if x.starts_with('-') && x.len() > 1 && free.is_empty() => {} x => free.push(x.to_string()) }
        i += 1;
    }
    let keep = |text: &[u8]| -> Out {
        use std::os::unix::fs::OpenOptionsExt;
        if let Err(e) = private_dir(dir, said) { return fail(e) }
        match std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&file).and_then(|mut f| f.write_all(text)) { Ok(()) => good(""), Err(e) => fail(e) }
    };
    match v {
        "set-buffer" => keep(free.join(" ").as_bytes()),
        "load-buffer" => match free.first().map(String::as_str) {
            Some("-") | None => keep(&input()),
            Some(f) => match std::fs::read(f) { Ok(t) => keep(&t), Err(e) => fail(format!("{f}: {e}")) },
        },
        "delete-buffer" => { crate::remove(&file); good("") }
        "show-buffer" => std::fs::read(&file).map_or_else(|_| fail(format!("no buffer {b}")), good),
        _ => {
            let Some(t) = t else { return fail("no current target") };
            let Ok(text) = std::fs::read(&file) else { return fail(format!("no buffer {b}")) };
            let text = String::from_utf8_lossy(&text).into_owned();
            let mut a: Vec<String> = vec!["paste-buffer".into()];
            if rest.iter().any(|x| x.starts_with('-') && !x.starts_with("--") && x.contains('p')) { a.push("-p".into()); }
            a.extend(["--".into(), text]);
            let o = ask(dir, &t, &a);
            if rest.iter().any(|x| x == "-d") { crate::remove(&file); }
            o
        }
    }
}

fn defaults(dir: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(dir.join("options")).unwrap_or_default().lines().filter_map(|l| l.split_once(' ')).map(|(k, v)| (k.into(), v.into())).collect()
}

fn set_default(dir: &Path, said: &Path, rest: &[String]) -> Out {
    let free: Vec<&String> = rest.iter().filter(|x| !x.starts_with('-')).collect();
    let mut d = defaults(dir);
    if let [k, v, ..] = free.as_slice() { d.insert(k.to_string(), v.to_string()); }
    let text: String = d.iter().map(|(k, v)| format!("{k} {v}\n")).collect();
    match private_dir(dir, said).and_then(|()| std::fs::write(dir.join("options"), text)) { Ok(()) => good(""), Err(e) => fail(e) }
}

/// Make the folder. Where [`short`] gave it a shorter name, that name is a link: the
/// files are where the caller asked, and end with that folder.
fn private_dir(dir: &Path, said: &Path) -> std::io::Result<()> {
    if dir == said { return own(dir) }
    own(said)?;
    if std::fs::read_link(dir).is_ok_and(|p| p == said) { return Ok(()) }
    if let Some(p) = dir.parent() { own(p)?; }
    crate::remove(dir);
    match std::os::unix::fs::symlink(said, dir) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && std::fs::read_link(dir).is_ok_and(|p| p == said) => Ok(()),
        r => r,
    }
}

/// A folder of this account's alone.
fn own(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let m = std::fs::symlink_metadata(dir)?;
    // /tmp is anyone's: a folder somebody else made there is not ours to trust.
    if m.uid() != uid() { return Err(std::io::Error::other(format!("{} belongs to another user", dir.display()))) }
    if m.is_dir() && m.mode() & 0o077 != 0 { std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?; }
    Ok(())
}

/// `run-shell CMD`: in the setting a worker's own terminal has (the same program,
/// the same launchd domain), which is what its one caller wants to test.
fn run_shell(dir: &Path, said: &Path, rest: &[String], env: &Env) -> Out {
    let Some(cmd) = rest.iter().find(|x| !x.starts_with('-')) else { return good("") };
    let name = format!("_run-{}", std::process::id());
    let o = create(dir, said, &["-d".into(), "-s".into(), name.clone(), "/bin/sh".into(), "-c".into(), cmd.clone()], env);
    if o.code != 0 { return o }
    let t = Instant::now();
    while socket(dir, &name).exists() && t.elapsed() < Duration::from_secs(60) { std::thread::sleep(Duration::from_millis(20)); }
    good("")
}

/// `new-session`. The terminal is a launchd job on macOS and a user scope under
/// systemd, so it has a CPU share of its own and outlives whoever asked for it.
fn create(dir: &Path, said: &Path, a: &[String], env: &Env) -> Out {
    let opts = defaults(dir);
    let on = |k: &str| opts.get(k).is_some_and(|v| v == "on");
    let (mut name, mut cwd) = (String::new(), env.get("PWD").cloned().unwrap_or_else(|| "/".into()));
    let (mut cols, mut rows) = ("220".to_string(), "50".to_string());
    let (mut extra, mut argv, mut detached, mut join) = (vec![], vec![], false, false);
    let mut i = 0;
    while i < a.len() {
        let x = a[i].as_str();
        let (f, glued) = if x.starts_with('-') && x.len() > 2 && !x.starts_with("--") && x.is_char_boundary(2) { (&x[..2], Some(x[2..].to_string())) } else { (x, None) };
        match f {
            "-s" | "-c" | "-x" | "-y" | "-e" | "-n" | "-t" | "-F" | "-f" => {
                let v = match glued { Some(g) => g, None => { i += 1; a.get(i).cloned().unwrap_or_default() } };
                match f { "-s" => name = v, "-c" => cwd = v, "-x" => cols = v, "-y" => rows = v, "-e" => extra.push(v), _ => {} }
            }
            "-d" => detached = true,
            "-A" => join = true,
            "--" => { argv = a[i + 1..].to_vec(); break }
            _ if x.starts_with('-') => {}
            _ => { argv = a[i..].to_vec(); break }
        }
        i += 1;
    }
    if name.is_empty() { name = (0..).map(|n| n.to_string()).find(|n| !socket(dir, n).exists()).unwrap_or_default(); }
    if !valid_name(&name) { return fail(format!("invalid session: {name}")) }
    if let Err(e) = private_dir(dir, said) { return fail(e) }
    let path = socket(dir, &name);
    if UnixStream::connect(&path).is_ok() { return if join { good("") } else { fail(format!("duplicate session: {name}")) } }
    crate::forget(dir, &name);
    if argv.is_empty() && !detached { return fail("open terminal failed: not a terminal; use -d") }
    let mut child: Env = if dir == fleet(env) { clean(env) } else { env.clone() };
    for k in ["TMUX", "TMUX_PANE", "XPC_SERVICE_NAME", "XPC_FLAGS", "OLDPWD", "_"] { child.remove(k); }
    child.insert("PWD".into(), cwd.clone());
    if !child.get("SHELL").is_some_and(|s| s.starts_with('/')) { child.insert("SHELL".into(), login_shell()); }
    let argv = host::command(argv, child.get("SHELL"));
    let id = format!("{:x}{:x}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64));
    let job = format!("io.amux.rmux.{}.{id}", name.chars().map(|c| if c.is_ascii_alphanumeric() || "-_".contains(c) { c } else { '_' }).collect::<String>());
    // SAFETY: umask has no failure; the second call puts back what the first read.
    let umask = unsafe { let m = libc::umask(0o077); libc::umask(m); m };
    let mut spec: Vec<String> = vec![dir.to_string_lossy().into(), name.clone(), cwd, cols, rows, opts.get("history-limit").cloned().unwrap_or_else(|| "50000".into()),
        (on("remain-on-exit") as u8).to_string(), umask.to_string(), job.clone(), argv.len().to_string(), ((dir == fleet(env)) as u8).to_string()];
    spec.extend(argv);
    spec.push(extra.len().to_string());
    spec.extend(extra);
    spec.extend(child.iter().map(|(k, v)| format!("{k}={v}")));
    let (file, err) = (dir.join(format!("{id}.spec")), dir.join(format!("{id}.err")));
    let words: Vec<&str> = spec.iter().map(String::as_str).collect();
    use std::os::unix::fs::OpenOptionsExt;
    // It holds the environment: private, and the terminal removes it as it reads it.
    if let Err(e) = std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&file).and_then(|mut f| f.write_all(&wire::join(&words))) { return fail(e) }
    let started = program().map_err(std::io::Error::other).and_then(|exe| launch(&exe, &file, &err, &job, dir));
    let t = Instant::now();
    let said = || std::fs::read_to_string(&err).unwrap_or_default().trim().to_string();
    let done = match started {
        Err(e) => Err(e.to_string()),
        Ok(()) => loop {
            if UnixStream::connect(&path).is_ok() { break Ok(()) }
            // The description goes once the terminal listens, so without either it ran
            // and ended before this looked: `new-session -d true`.
            if !file.exists() && !path.exists() && t.elapsed() > Duration::from_millis(300) { let s = said(); break if s.is_empty() { Ok(()) } else { Err(s) } }
            if t.elapsed() > ANSWER { break Err(format!("the terminal did not start in {} s: {}", ANSWER.as_secs(), said())) }
            std::thread::sleep(Duration::from_millis(2));
        },
    };
    crate::remove(&file);
    crate::remove(&err);
    match done { Ok(()) => good(""), Err(e) => fail(format!("create session failed: {e}")) }
}

/// What a fleet terminal starts from: a login's basics, never the caller's whole
/// environment. The server's holds keys no worker should be given.
fn clean(env: &Env) -> Env {
    env.iter().filter(|(k, _)| matches!(k.as_str(), "HOME" | "USER" | "LOGNAME" | "SHELL" | "PATH" | "TMPDIR" | "SSH_AUTH_SOCK" | "LANG" | "TZ" | "AMUX_BIN" | "AMUX_HOME" | "XDG_RUNTIME_DIR" | "DBUS_SESSION_BUS_ADDRESS" | "DISPLAY")
        || k.starts_with("LC_")).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// The program that hosts a terminal: `$RMUX_PROGRAM`, else this one.
fn program() -> std::io::Result<PathBuf> {
    match std::env::var_os("RMUX_PROGRAM").filter(|p| !p.is_empty()) { Some(p) => Ok(p.into()), None => std::env::current_exe()?.canonicalize() }
}

#[cfg(target_os = "macos")]
fn launch(exe: &Path, spec: &Path, err: &Path, job: &str, dir: &Path) -> std::io::Result<()> {
    let x = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let plist = dir.join(format!("{job}.plist"));
    std::fs::write(&plist, format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict><key>Label</key><string>{}</string><key>ProgramArguments</key><array><string>{}</string><string>rmux-host</string><string>{}</string></array><key>RunAtLoad</key><true/><key>ProcessType</key><string>Interactive</string><key>AbandonProcessGroup</key><true/><key>StandardErrorPath</key><string>{}</string></dict></plist>\n",
        x(job), x(&exe.to_string_lossy()), x(&spec.to_string_lossy()), x(&err.to_string_lossy())))?;
    let ok = Command::new("/bin/launchctl").args(["bootstrap", &format!("gui/{}", uid())]).arg(&plist).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status()?.success();
    crate::remove(&plist);
    if ok { return Ok(()) }
    // No login session (ssh to a Mac nobody is logged in to): it still starts, in
    // the caller's CPU share.
    crate::say!("rmux verdict=launchd_refused job={job}");
    detached(Command::new(exe), spec, err)
}

#[cfg(not(target_os = "macos"))]
fn launch(exe: &Path, spec: &Path, err: &Path, job: &str, _dir: &Path) -> std::io::Result<()> {
    // Under systemd a service's children end with it; a scope of its own does not.
    if std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|d| Path::new(&d).join("systemd").is_dir()) {
        let mut c = Command::new("systemd-run");
        c.args(["--user", "--scope", "--quiet", "--collect", &format!("--unit={job}")]).arg(exe);
        if Command::new("systemctl").args(["--user", "is-system-running"]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok() && detached(c, spec, err).is_ok() { return Ok(()) }
    }
    detached(Command::new(exe), spec, err)
}

fn detached(mut c: Command, spec: &Path, err: &Path) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    let e = std::fs::File::create(err)?;
    c.arg("rmux-host").arg(spec).stdin(Stdio::null()).stdout(Stdio::null()).stderr(e).process_group(0);
    // Reaped by a thread, so a long-lived caller keeps no zombie.
    let mut child = c.spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Take a job off launchd's list.
pub(crate) fn bootout(job: &str) {
    if cfg!(target_os = "macos") && !job.is_empty() {
        if let Ok(mut c) = Command::new("/bin/launchctl").args(["bootout", &format!("gui/{}/{job}", uid())]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
            std::thread::spawn(move || c.wait());
        }
    }
}

/// The job outlives its process in launchd's list until it is removed.
pub fn remove_job(job: &str) {
    if cfg!(target_os = "macos") {
        bootout(job);
        // bootout ends this process; give it the moment it takes.
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn host_main(file: &str) -> i32 {
    let read = std::fs::read(file);
    let code = host_from(file, read);
    // Normally gone already: `host::main` removes it once the terminal listens.
    crate::remove(file);
    code
}

fn host_from(file: &str, read: std::io::Result<Vec<u8>>) -> i32 {
    let w = match read { Ok(b) => wire::split(&b), Err(e) => { crate::say!("{file}: {e}"); return 1 } };
    let n: usize = w.get(9).and_then(|n| n.parse().ok()).unwrap_or(0);
    let own: usize = w.get(11 + n).and_then(|n| n.parse().ok()).unwrap_or(usize::MAX);
    if n == 0 || own == usize::MAX || w.len() < 12 + n + own { crate::say!("the terminal's description is incomplete"); return 1 }
    let pairs = |w: &[String]| w.iter().filter_map(|e| e.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let size = |i: usize, d: u16| w[i].parse().ok().filter(|v| *v > 0).unwrap_or(d);
    let spec = host::Spec {
        dir: PathBuf::from(&w[0]), name: w[1].clone(), cwd: PathBuf::from(&w[2]), cols: size(3, 220), rows: size(4, 50),
        history: w[5].parse().unwrap_or(50_000), remain: w[6] == "1", umask: w[7].parse().unwrap_or(0o022),
        said: file.into(), job: Some(w[8].clone()), argv: w[11..11 + n].to_vec(), fleet: w[10] == "1",
        env: pairs(&w[12 + n..12 + n + own]), base: pairs(&w[12 + n + own..]),
    };
    match host::main(spec) { Ok(()) => 0, Err(e) => { crate::say!("{e}"); 1 } }
}

/// This program under the name `tmux`, or as `rmux-host`. None for anything else.
pub fn main_if_called() -> Option<i32> {
    let mut a = std::env::args();
    let me = a.next()?;
    let args: Vec<String> = a.collect();
    if args.first().map(String::as_str) == Some("rmux-host") {
        let fd = args.get(2).and_then(|f| f.parse().ok());
        return Some(match (args.get(1)?.as_str(), fd) {
            ("--can-take", Some(fd)) => match crate::handover::Live::load(fd) { Ok(_) => { println!("yes"); 0 } Err(e) => { println!("{e}"); 1 } },
            ("--take", Some(fd)) => match crate::handover::Live::load(fd).and_then(host::take) { Ok(()) => 0, Err(e) => { crate::say!("rmux verdict=takeover_failed error={e}"); 1 } },
            (file, _) => host_main(file),
        });
    }
    if Path::new(&me).file_name()? != "tmux" { return None }
    let env = environment();
    // A person's `tmux` with no words, `new -s x` without -d, or an attach.
    let p = match globals(&args) { Ok(p) => p, Err(o) => { let _ = std::io::stdout().write_all(&o.out); return Some(0) } };
    let dir = folder(p.sock.as_deref(), p.label.as_deref(), &env);
    let v = p.rest.first().map_or(Some("new-session"), |v| verb(v));
    if v == Some("attach-session") {
        let n = flag(&p.rest[1..], "-t").map(|t| crate::resolve(&dir, &t)).or_else(|| names(&dir).pop());
        if let (Some(n), true, Some(bin)) = (&n, dir == fleet(&env), old::tmux()) {
            if !socket(&dir, n).exists() && old::has(bin, n) {
                use std::os::unix::process::CommandExt;
                crate::say!("{}", Command::new(bin).args(&args).exec());
                return Some(1);
            }
        }
        return Some(n.map_or_else(|| { crate::say!("no sessions"); 1 }, |n| attach(&dir, &n)));
    }
    // SAFETY: asks whether stdin is a terminal.
    if v == Some("new-session") && !p.rest.iter().any(|x| x == "-d") && unsafe { libc::isatty(0) } == 1 {
        let mut r: Vec<String> = p.rest.iter().skip(1).cloned().collect();
        let n = flag(&r, "-s").unwrap_or_else(|| (0..).map(|n| n.to_string()).find(|n| !socket(&dir, n).exists()).unwrap_or_default());
        if flag(&r, "-s").is_none() { r.splice(0..0, ["-s".to_string(), n.clone()]); }
        r.insert(0, "-d".into());
        let o = create(&dir, &asked(p.sock.as_deref(), p.label.as_deref(), &env), &r, &env);
        if o.code != 0 { let _ = std::io::stderr().write_all(&o.err); return Some(1) }
        return Some(attach(&dir, &n));
    }
    let o = run(&args, &env, &mut || { let mut b = vec![]; let _ = std::io::stdin().read_to_end(&mut b); b });
    // An answer that did not all arrive is not a success: half a screen is not a screen.
    let mut to = std::io::stdout();
    let told = to.write_all(&o.out).and_then(|()| to.flush()).and_then(|()| std::io::stderr().write_all(&o.err));
    Some(if told.is_err() { (o.code as i32).max(1) } else { o.code as i32 })
}

/// A person's view. `C-b d` or `C-a d` leaves it; everything else is typed.
fn attach(dir: &Path, name: &str) -> i32 {
    let Ok(mut s) = UnixStream::connect(socket(dir, name)) else { crate::say!("can't find session: {name}"); return 1 };
    if let Err(e) = wire::send(&mut s, 0, b"attach-session") { crate::say!("{e}"); return 1 }
    // SAFETY: plain terminal calls on this process's own stdin.
    let old = unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut t) != 0 { crate::say!("open terminal failed: not a terminal"); return 1 }
        let mut r = t;
        libc::cfmakeraw(&mut r);
        libc::tcsetattr(0, libc::TCSANOW, &r);
        t
    };
    let size = || { let mut w: libc::winsize = unsafe { std::mem::zeroed() }; unsafe { libc::ioctl(0, libc::TIOCGWINSZ as _, &mut w) }; (w.ws_row, w.ws_col) };
    let left = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let (Ok(w), Ok(k)) = (s.try_clone(), s.try_clone()) {
        let w = std::sync::Arc::new(std::sync::Mutex::new(w));
        let (w2, l2) = (w.clone(), left.clone());
        std::thread::spawn(move || { let mut last = (0, 0); loop {
            let now = size();
            if now != last && now.0 > 0 { last = now; let b = [now.0.to_le_bytes(), now.1.to_le_bytes()].concat(); if let Ok(mut w) = w2.lock() { if wire::send(&mut *w, 1, &b).is_err() { return } } }
            std::thread::sleep(Duration::from_millis(150));
        }});
        std::thread::spawn(move || {
            let (mut b, mut prefix) = ([0u8; 4096], None);
            while let Ok(n) = std::io::stdin().read(&mut b) {
                let mut keys = vec![];
                for c in &b[..n] {
                    match (prefix.take(), *c) {
                        (Some(_), b'd' | 4) => { l2.store(true, std::sync::atomic::Ordering::SeqCst); crate::hang_up(&k); return }
                        (Some(p), c) if c == p => keys.push(c), // twice: one for the program
                        (Some(p), c) => keys.extend([p, c]),
                        (None, 1 | 2) => prefix = Some(*c),
                        (None, c) => keys.push(c),
                    }
                }
                if n == 0 { crate::hang_up(&k); return }
                if !keys.is_empty() { if let Ok(mut w) = w.lock() { if wire::send(&mut *w, 0, &keys).is_err() { return } } }
            }
        });
    }
    let (mut b, mut out) = (vec![0u8; 65536], std::io::stdout());
    while let Ok(n) = s.read(&mut b) {
        // Flushed each time: stdout holds back everything after the last newline.
        if n == 0 || out.write_all(&b[..n]).and_then(|()| out.flush()).is_err() { break }
    }
    // What the program turned on is turned off: colours, mouse, paste marks, focus, a hidden cursor.
    let there = out.write_all(b"\x1b[m\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?1004l\x1b[?1l\x1b[?1049l\x1b[?25h\x1b[999H\r\n").and_then(|()| out.flush()).is_ok();
    // SAFETY: puts back the modes read above.
    unsafe { libc::tcsetattr(0, libc::TCSANOW, &old) };
    // Its window may be gone, and a print to nowhere is a panic.
    if !there {} else if left.load(std::sync::atomic::Ordering::SeqCst) { println!("[detached (from session {name})]") } else { println!("[exited]") }
    0
}
