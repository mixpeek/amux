//! Runs one command of an App's repository with nothing of amux's in reach
//! (docs/design/apps-cicd.md, "Threat model").
//!
//! The command gets an empty environment, its own checkout and temp folder,
//! the system's tools read-only, and no network, loopback included: amux's own
//! API trusts this machine. macOS uses Seatbelt with deny by default, Linux
//! uses bubblewrap. A host with neither refuses; nothing runs unconfined.
//!
//! This is separate from customer_isolation.rs, which wraps a worker that must
//! keep its network, home and credentials. Here every one of those is absent.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// Largest file a command may write, in 512-byte blocks (512 MB).
const FILE_BLOCKS: u64 = 1_048_576;
/// Read-only tool folders the owner adds, colon separated. Their `bin` (or the
/// folder itself) goes on PATH.
pub const TOOLCHAIN_ENV: &str = "AMUX_APPS_TOOLCHAIN_DIRS";

/// The folders one run may use: `src` is the checkout, `tmp` its HOME and TMPDIR.
pub struct Room {
    pub root: PathBuf,
}

impl Room {
    pub fn new(root: &Path) -> std::io::Result<Room> {
        std::fs::create_dir_all(root.join("src"))?;
        std::fs::create_dir_all(root.join("tmp"))?;
        // Seatbelt and bwrap match real paths, and /var and /tmp are links on macOS.
        Ok(Room { root: root.canonicalize()? })
    }
    pub fn src(&self) -> PathBuf {
        self.root.join("src")
    }
}

#[derive(Debug, PartialEq)]
pub enum Ended {
    Exit(i32),
    TimedOut,
}

/// Which sandbox this host has, or why it has none.
pub fn runner() -> Result<&'static str, String> {
    if cfg!(target_os = "macos") {
        if Path::new("/usr/bin/sandbox-exec").is_file() {
            return Ok("seatbelt");
        }
        return Err("this Mac has no /usr/bin/sandbox-exec".into());
    }
    let works = std::process::Command::new("bwrap")
        .args(["--unshare-all", "--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match works {
        Ok(s) if s.success() => Ok("bwrap"),
        Ok(_) => Err("bwrap is installed but could not start a namespace".into()),
        Err(_) => Err("bwrap is not installed".into()),
    }
}

fn toolchains() -> Vec<PathBuf> {
    std::env::var(TOOLCHAIN_ENV)
        .unwrap_or_default()
        .split(':')
        .filter(|s| s.starts_with('/') && !s.contains(['"', '\\', '(', ')']))
        .filter_map(|s| Path::new(s).canonicalize().ok())
        .filter(|p| p.is_dir() && p.components().count() > 2)
        .collect()
}

fn path_var(tools: &[PathBuf]) -> String {
    let mut dirs: Vec<String> = tools
        .iter()
        .map(|t| if t.join("bin").is_dir() { t.join("bin") } else { t.clone() })
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    dirs.extend(["/usr/local/bin", "/opt/homebrew/bin", "/usr/bin", "/bin"].map(String::from));
    dirs.join(":")
}

/// Carries connections from the socket amux opened, on fd `argv[1]`, to the App's
/// port inside its own network namespace, where nothing else is.
const BRIDGE: &str = r#"
import socket, sys, threading
s = socket.socket(fileno=int(sys.argv[1])); p = int(sys.argv[2])
def pipe(a, b):
    try:
        while True:
            d = a.recv(65536)
            if not d: break
            b.sendall(d)
    except OSError: pass
    try: b.shutdown(socket.SHUT_WR)
    except OSError: pass
def one(c):
    u = None
    for h in ('127.0.0.1', '::1'):
        try: u = socket.create_connection((h, p), 5); break
        except OSError: pass
    if u:
        u.settimeout(None)
        t = threading.Thread(target=pipe, args=(c, u), daemon=True); t.start()
        pipe(u, c); t.join(); u.close()
    c.close()
while True:
    c, _ = s.accept()
    threading.Thread(target=one, args=(c,), daemon=True).start()
"#;

/// Start an App's long-running command in `room` and leave it running. It
/// listens on `$PORT`, the port `at` holds, and reaches no other address. `data`
/// is the one folder it keeps between versions. `name` is in its command line.
///
/// When the command ends, everything it started ends with it: a process left
/// behind would hold the port and make a dead version look alive.
pub fn serve(room: &Room, command: &str, at: std::net::TcpListener, data: &Path, name: &str, env: &[(&str, String)], out: &Path) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let kind = runner()?;
    let tools = toolchains();
    let port = at.local_addr().map_err(|e| e.to_string())?.port();
    let file = std::fs::OpenOptions::new().create(true).append(true).open(out).map_err(|e| format!("log file: {e}"))?;
    let err = file.try_clone().map_err(|e| format!("log file: {e}"))?;
    let tmp = room.root.join("tmp");
    let mut keep = None;
    let mut cmd = if kind == "seatbelt" {
        let out = out.canonicalize().map_err(|e| format!("log file: {e}"))?;
        let parents: String = data.ancestors().skip(1).map(|p| format!(" (literal \"{}\")", p.display())).collect();
        let more = format!("(allow file-read* file-write* (subpath \"{}\"))\n(allow file-read-metadata{parents})\n\
            (allow network-bind (local ip \"localhost:{port}\"))\n(allow network-inbound (local ip \"localhost:{port}\"))\n", data.display());
        // The App binds the port itself.
        drop(at);
        let mut c = std::process::Command::new("/usr/bin/sandbox-exec");
        c.arg("-p").arg(seatbelt(&room.root, &out, &tools) + &more);
        c.args(["/bin/sh", "-c", "ulimit -c 0; /bin/sh -c \"$1\"; kill -s KILL 0", name, command]);
        c
    } else {
        use std::os::fd::AsRawFd;
        let fd = at.as_raw_fd();
        keep = Some(at);
        let mut c = std::process::Command::new("bwrap");
        // It outlives this server, so it is not tied to the thread that starts it.
        c.args(bwrap(&room.root, &tools).into_iter().filter(|a| a != "--die-with-parent"));
        c.arg("--bind").arg(data).arg(data).arg("--chdir").arg(room.src()).arg("--");
        c.args(["/bin/sh", "-c", "ulimit -c 0; python3 -c \"$2\" \"$3\" \"$PORT\" & /bin/sh -c \"$1\"; kill -s KILL -- -1", name, command, BRIDGE]).arg(fd.to_string());
        // SAFETY: fcntl is async-signal-safe; it lets this one descriptor pass to the child.
        unsafe {
            c.pre_exec(move || if libc::fcntl(fd, libc::F_SETFD, 0) == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
        }
        c
    };
    cmd.current_dir(room.src()).env_clear().env("PATH", path_var(&tools)).env("HOME", &tmp).env("TMPDIR", &tmp).env("LANG", "C.UTF-8")
        .env("PORT", port.to_string()).env("HOST", "127.0.0.1").envs(env.iter().map(|(k, v)| (*k, v.as_str())))
        .stdin(Stdio::null()).stdout(file).stderr(err);
    // SAFETY: setsid is async-signal-safe: its own session, so ending this server ends nothing here.
    unsafe {
        cmd.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let started = cmd.spawn().map_err(|e| format!("could not start the App: {e}"));
    drop(keep);
    // Collected when it ends, or the process list would keep it as a zombie.
    started.map(|mut c| {
        std::thread::spawn(move || c.wait());
    })
}

/// Homebrew's OpenSSL settings and public certificates, which its Node reads
/// before it runs anything. Its `private` folder is not in this.
const HOMEBREW_TLS: &str = "^(/opt/homebrew|/usr/local)/etc/(openssl(@[0-9.]+)?/(openssl[.]cnf|cert[.]pem|certs(/.*)?)|ca-certificates/cert[.]pem)$";

/// The Seatbelt profile: deny everything, then the system's tools, then this room.
/// `out` is where the command's output goes: programs such as `cat` look at their
/// own output before writing, so its metadata alone is readable.
fn seatbelt(room: &Path, out: &Path, tools: &[PathBuf]) -> String {
    let sub = |p: &str| format!("(subpath \"{p}\")");
    let mut parents = String::new();
    for base in std::iter::once(room).chain(tools.iter().map(PathBuf::as_path)) {
        for p in base.ancestors().skip(1) {
            parents.push_str(&format!(" (literal \"{}\")", p.display()));
        }
    }
    let mut read: Vec<String> = ["/usr/lib", "/usr/bin", "/usr/sbin", "/usr/share", "/usr/libexec", "/bin", "/sbin", "/System",
        "/Library/Apple", "/Library/Developer", "/Library/Frameworks", "/private/var/db/dyld", "/private/var/db/timezone", "/private/etc/ssl"]
        .iter().map(|p| sub(p)).collect();
    for prefix in ["/usr/local", "/opt/homebrew"] {
        read.extend(["bin", "lib", "opt", "Cellar", "share"].iter().map(|d| sub(&format!("{prefix}/{d}"))));
    }
    read.extend(tools.iter().map(|t| sub(&t.to_string_lossy())));
    format!(
        "(version 1)\n(deny default)\n(allow process-fork)\n(allow process-exec)\n\
         (allow signal (target same-sandbox))\n(allow process-info* (target same-sandbox))\n(allow sysctl-read)\n\
         (allow file-read-metadata (literal \"{}\"))\n\
         (allow file-read-metadata{parents} (literal \"/etc\") (literal \"/tmp\") (literal \"/var\") (literal \"/usr\") (literal \"/usr/local\") (literal \"/opt\") (literal \"/Library\"))\n\
         (allow file-read* (literal \"/\") (literal \"/private/etc/localtime\") (literal \"/private/var/select/sh\") (literal \"/private/var/select/developer_dir\") \
         (literal \"/dev/random\") (literal \"/dev/urandom\") (subpath \"/dev/fd\") {})\n\
         (allow file-read* (regex #\"{HOMEBREW_TLS}\"))\n\
         (allow file-read* file-write* (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/dtracehelper\") {})\n",
        out.display(),
        read.join(" "),
        sub(&room.to_string_lossy()),
    )
}

/// bubblewrap's arguments: an empty root holding the system's tools and this room.
fn bwrap(room: &Path, tools: &[PathBuf]) -> Vec<String> {
    let mut a: Vec<String> = ["--unshare-all", "--die-with-parent", "--new-session", "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"]
        .map(String::from).to_vec();
    for p in ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc/alternatives", "/etc/ld.so.cache", "/etc/ssl/certs", "/etc/localtime"] {
        a.extend(["--ro-bind-try".into(), p.into(), p.into()]);
    }
    for t in tools {
        let t = t.to_string_lossy().into_owned();
        a.extend(["--ro-bind".into(), t.clone(), t]);
    }
    let r = room.to_string_lossy().into_owned();
    a.extend(["--bind".into(), r.clone(), r]);
    a
}

/// Run `argv` in `room`, its output going to `out`. The whole process group is
/// killed when it ends or when `limit` passes.
pub async fn run(room: &Room, argv: &[&str], env: &[(&str, String)], out: &Path, limit: Duration) -> Result<Ended, String> {
    let kind = tokio::task::spawn_blocking(runner).await.map_err(|e| e.to_string())??;
    let tools = toolchains();
    let src = room.src();
    let file = std::fs::File::create(out).map_err(|e| format!("log file: {e}"))?;
    let err = file.try_clone().map_err(|e| format!("log file: {e}"))?;
    let mut cmd = if kind == "seatbelt" {
        let mut c = tokio::process::Command::new("/usr/bin/sandbox-exec");
        let out = out.canonicalize().map_err(|e| format!("log file: {e}"))?;
        c.arg("-p").arg(seatbelt(&room.root, &out, &tools));
        c
    } else {
        let mut c = tokio::process::Command::new("bwrap");
        c.args(bwrap(&room.root, &tools)).arg("--chdir").arg(&src).arg("--");
        c
    };
    let tmp = room.root.join("tmp");
    cmd.args(["/bin/sh", "-c", &format!("ulimit -c 0; ulimit -f {FILE_BLOCKS}; exec \"$@\""), "amux-app"])
        .args(argv)
        .current_dir(&src)
        .env_clear()
        .env("PATH", path_var(&tools))
        .env("HOME", &tmp)
        .env("TMPDIR", &tmp)
        .env("LANG", "C.UTF-8")
        .env("CI", "true")
        .envs(env.iter().map(|(k, v)| (*k, v.as_str())))
        .stdin(Stdio::null())
        .stdout(file)
        .stderr(err)
        .process_group(0)
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| format!("could not start the sandbox: {e}"))?;
    let pid = child.id().unwrap_or(0) as i32;
    let ended = tokio::time::timeout(limit, child.wait()).await;
    if pid > 1 {
        // SAFETY: a signal to the group this call created; what the command left behind ends too.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    match ended {
        Ok(Ok(s)) => Ok(Ended::Exit(s.code().unwrap_or(-1))),
        Ok(Err(e)) => Err(format!("the sandbox could not be waited for: {e}")),
        Err(_) => {
            child.wait().await.map_err(|e| format!("the command ran past its limit and could not be collected: {e}"))?;
            Ok(Ended::TimedOut)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As in tests/app_cicd.rs: no sandbox is a skip that says so, and a failure where CI requires one.
    fn absent() -> bool {
        let r = runner();
        assert!(r.is_ok() || std::env::var("AMUX_REQUIRE_APP_SANDBOX").is_err(), "this run must have a sandbox: {r:?}");
        if let Err(why) = &r {
            eprintln!("SKIPPED, not passed: no sandbox on this host ({why})");
        }
        r.is_err()
    }

    async fn sh(room: &Room, script: &str, secs: u64) -> (Ended, String) {
        let out = room.root.with_extension("log");
        let e = run(room, &["/bin/sh", "-c", script], &[], &out, Duration::from_secs(secs)).await.expect("a sandbox on this host");
        (e, String::from_utf8_lossy(&std::fs::read(&out).unwrap()).into_owned())
    }

    #[tokio::test]
    async fn a_command_reaches_its_checkout_and_nothing_else() {
        if absent() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let base = d.path().canonicalize().unwrap();
        std::fs::write(base.join("private.txt"), "SECRET=hunter2").unwrap();
        let room = Room::new(&base.join("run")).unwrap();
        std::fs::write(room.src().join("a.txt"), "mine").unwrap();
        let (e, o) = sh(&room, "cat a.txt && echo w > b.txt && cat b.txt", 20).await;
        assert_eq!((e, o.as_str()), (Ended::Exit(0), "minew\n"));
        let (e, o) = sh(&room, &format!("cat {}", base.join("private.txt").display()), 20).await;
        assert!(e != Ended::Exit(0) && !o.contains("hunter2"), "{e:?} {o}");
        let (e, _) = sh(&room, &format!("echo x > {}", base.join("planted").display()), 20).await;
        assert!(!base.join("planted").exists(), "{e:?}");
        let home = std::env::var("HOME").unwrap();
        let (e, o) = sh(&room, &format!("ls {home}"), 20).await;
        assert_ne!(e, Ended::Exit(0), "{o}");
        let (_, o) = sh(&room, "env", 20).await;
        assert!(!o.contains("AMUX") && !o.contains("CARGO") && !o.contains(&format!("HOME={home}\n")), "{o}");
    }

    #[tokio::test]
    async fn a_command_cannot_reach_this_machines_ports() {
        if absent() {
            return;
        }
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        // The same probe outside the sandbox connects, so a refusal below is the sandbox's.
        let probe = format!("import socket; socket.create_connection(('127.0.0.1', {port}), 3); print('conn' + 'ected')");
        let open = tokio::process::Command::new("python3").args(["-c", &probe]).output().await.unwrap();
        assert!(String::from_utf8_lossy(&open.stdout).contains("connected"), "{open:?}");
        let d = tempfile::tempdir().unwrap();
        let room = Room::new(&d.path().join("run")).unwrap();
        let (e, o) = sh(&room, &format!("python3 -c \"{probe}\""), 20).await;
        assert!(e != Ended::Exit(0) && !o.contains("connected") && o.contains("Error"), "{e:?} {o}");
    }

    #[tokio::test]
    async fn a_command_past_its_limit_is_ended() {
        if absent() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let room = Room::new(&d.path().join("run")).unwrap();
        let at = std::time::Instant::now();
        let (e, _) = sh(&room, "sleep 60 & sleep 60", 1).await;
        assert_eq!(e, Ended::TimedOut);
        assert!(at.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_profile_starts_from_deny_and_names_no_home() {
        let p = seatbelt(Path::new("/private/x/run"), Path::new("/private/x/run.log"), &[]);
        assert!(p.starts_with("(version 1)\n(deny default)"));
        assert!(!p.contains("network") && !p.contains("mach-lookup") && !p.contains("(subpath \"/Users"), "{p}");
        let a = bwrap(Path::new("/x/run"), &[]);
        assert!(a.contains(&"--unshare-all".to_string()) && !a.iter().any(|s| s == "/" || s == "/home" || s == "/root" || s == "--share-net"), "{a:?}");
    }
}
