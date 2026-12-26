//! What this computer can show: its own X11 screen, and a private desktop for
//! a server with no monitor (as Chrome Remote Desktop does on Linux).

use crate::Screen;

/// One entry in the Screens tab that this server itself can open.
#[derive(Debug, Clone, PartialEq)]
pub struct Local {
    pub id: String,
    pub name: String,
    /// "screen", "desktop" or "test".
    pub kind: &'static str,
    pub ready: bool,
    /// What to do when it is not ready, in a sentence.
    pub why: String,
}

pub const SCREEN: &str = "server-screen";
pub const DESKTOP: &str = "server-desktop";
pub const TEST: &str = "server-test";

fn test_screen_on() -> bool {
    std::env::var("AMUX_SCREENS_TEST").is_ok_and(|v| v == "1")
}

/// Everything this server can open itself. Empty on a Mac, whose host is the app.
pub fn local(hostname: &str, home: &std::path::Path) -> Vec<Local> {
    let mut out = vec![];
    if test_screen_on() {
        out.push(Local { id: TEST.into(), name: "Test screen".into(), kind: "test", ready: crate::encoder::available(), why: String::new() });
    }
    out.extend(platform::local(hostname, home));
    out
}

pub fn open(id: &str, home: &std::path::Path) -> Result<Box<dyn Screen>, String> {
    if id == TEST && test_screen_on() {
        return Ok(Box::new(crate::synthetic::Synthetic::new(1920, 1080)));
    }
    platform::open(id, home)
}

#[cfg(not(target_os = "linux"))]
mod platform {
    pub fn local(_: &str, _: &std::path::Path) -> Vec<super::Local> {
        vec![]
    }
    pub fn open(id: &str, _: &std::path::Path) -> Result<Box<dyn super::Screen>, String> {
        Err(format!("this server cannot open {id} itself"))
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use crate::x11::X11;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const NO_FFMPEG: &str = "Install ffmpeg on the server (sudo apt install ffmpeg), then open this again.";

    /// A desktop somebody is signed in to, read from their own processes.
    #[derive(Debug, Clone, PartialEq)]
    struct Seat {
        display: String,
        authority: Option<String>,
        wayland: bool,
    }

    fn seat_from(env: &BTreeMap<String, String>) -> Option<Seat> {
        let display = env.get("DISPLAY").filter(|d| d.starts_with(':'))?;
        Some(Seat {
            display: display.clone(),
            authority: env.get("XAUTHORITY").filter(|a| !a.is_empty()).cloned(),
            wayland: env.get("XDG_SESSION_TYPE").is_some_and(|t| t == "wayland") || env.contains_key("WAYLAND_DISPLAY"),
        })
    }

    fn environ(raw: &[u8]) -> BTreeMap<String, String> {
        raw.split(|b| *b == 0)
            .filter_map(|kv| std::str::from_utf8(kv).ok()?.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// The server usually starts from systemd, with no DISPLAY of its own, so
    /// the signed-in desktop is found through this user's running programs.
    fn seat(ours: Option<&str>) -> Option<Seat> {
        let own = seat_from(&std::env::vars().collect());
        let not_ours = |s: &Seat| ours != Some(s.display.as_str());
        if let Some(s) = own.filter(not_ours) {
            return Some(s);
        }
        std::fs::read_dir("/proc").ok()?.flatten()
            .filter(|e| e.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()))
            .filter_map(|e| std::fs::read(e.path().join("environ")).ok())
            .filter_map(|raw| seat_from(&environ(&raw)))
            .find(not_ours)
    }

    fn on_path(program: &str) -> bool {
        std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(program).is_file()))
    }

    fn state_file(home: &Path) -> PathBuf {
        home.join("screens").join("desktop.json")
    }

    /// The private desktop's display, while its X server runs.
    fn running(home: &Path) -> Option<(String, String)> {
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(state_file(home)).ok()?).ok()?;
        let pid = v["pid"].as_u64()?;
        let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
        (name.trim() == "Xvfb").then_some(())?;
        Some((v["display"].as_str()?.to_string(), v["authority"].as_str()?.to_string()))
    }

    pub fn local(hostname: &str, home: &Path) -> Vec<Local> {
        let ffmpeg = crate::encoder::available();
        let ours = running(home);
        let mut out = vec![];
        if let Some(s) = seat(ours.as_ref().map(|(d, _)| d.as_str())) {
            let why = if s.wayland {
                "This desktop runs Wayland, which does not let another program see the screen. Choose \"Xorg\" on the sign-in page to share it, or open the private desktop."
            } else if !ffmpeg { NO_FFMPEG } else { "" };
            out.push(Local { id: SCREEN.into(), name: hostname.into(), kind: "screen", ready: why.is_empty(), why: why.into() });
        }
        let why = if !on_path("Xvfb") {
            "Install a desktop for it on the server: sudo apt install xvfb xfce4 dbus-x11 ffmpeg"
        } else if !ffmpeg { NO_FFMPEG } else { "" };
        out.push(Local { id: DESKTOP.into(), name: format!("{hostname} (private desktop)"), kind: "desktop", ready: why.is_empty(), why: why.into() });
        out
    }

    pub fn open(id: &str, home: &Path) -> Result<Box<dyn Screen>, String> {
        let (display, authority) = match id {
            SCREEN => {
                let ours = running(home);
                let s = seat(ours.as_ref().map(|(d, _)| d.as_str())).ok_or("nobody is signed in to a desktop on this computer")?;
                (s.display, s.authority)
            }
            DESKTOP => {
                let (d, a) = desktop(home)?;
                (d, Some(a))
            }
            _ => return Err(format!("this server has no screen called {id}")),
        };
        Ok(Box::new(X11::open(&display, authority.as_deref())?))
    }

    /// The private desktop, started on first use. It outlives the session and
    /// the server, so what was open there is still open next time.
    fn desktop(home: &Path) -> Result<(String, String), String> {
        static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _held = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(d) = running(home) {
            return Ok(d);
        }
        let dir = home.join("screens");
        std::fs::create_dir_all(&dir).map_err(|e| format!("could not make {}: {e}", dir.display()))?;
        let number = (20..100).find(|n| !Path::new(&format!("/tmp/.X11-unix/X{n}")).exists() && !Path::new(&format!("/tmp/.X{n}-lock")).exists())
            .ok_or("no free display number")?;
        let name = format!(":{number}");
        let authority = dir.join("desktop.xauth");
        // Without a cookie any local user could open this desktop.
        write_private(&authority, &xauth_record(&number.to_string(), &cookie()?))?;
        let size = std::env::var("AMUX_SCREENS_DESKTOP_SIZE").ok().filter(|s| valid_size(s)).unwrap_or_else(|| "1920x1200".into());
        let log = std::fs::File::create(dir.join("desktop.log")).map_err(|e| e.to_string())?;
        let quiet = |c: &mut Command| -> Result<(), String> {
            use std::os::unix::process::CommandExt;
            c.stdin(Stdio::null()).stdout(log.try_clone().map_err(|e| e.to_string())?).stderr(log.try_clone().map_err(|e| e.to_string())?);
            // Its own session, so it is not a job of the server's terminal.
            // SAFETY: setsid is async-signal-safe and touches no memory.
            unsafe { c.pre_exec(|| { libc::setsid(); Ok(()) }) };
            Ok(())
        };
        let mut x = Command::new("Xvfb");
        x.args([&name, "-screen", "0", &format!("{size}x24"), "-nolisten", "tcp", "-noreset", "-auth"]).arg(&authority);
        quiet(&mut x)?;
        let mut child = x.spawn().map_err(|e| format!("the private desktop did not start: {e}"))?;
        let started = Instant::now();
        while !Path::new(&format!("/tmp/.X11-unix/X{number}")).exists() {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!("the private desktop ended at once ({status}); see {}", dir.join("desktop.log").display()));
            }
            if started.elapsed() > Duration::from_secs(8) {
                crate::unheeded("preparing the private desktop", child.kill());
                return Err("the private desktop did not come up within 8 seconds".into());
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        let auth = authority.display().to_string();
        let state = serde_json::json!({ "display": name, "authority": auth, "pid": child.id() });
        write_private(&state_file(home), state.to_string().as_bytes())?;
        std::thread::spawn(move || child.wait());
        if let Some((program, args)) = session_program() {
            let mut c = Command::new(&program);
            c.args(args).env("DISPLAY", &name).env("XAUTHORITY", &auth).env("XDG_SESSION_TYPE", "x11").env_remove("WAYLAND_DISPLAY");
            // A server started by systemd has no locale, and in none a terminal
            // drops every letter outside ASCII.
            if ["LC_ALL", "LC_CTYPE", "LANG"].iter().all(|k| std::env::var_os(k).is_none_or(|v| v.is_empty())) {
                c.env("LANG", "C.UTF-8");
            }
            quiet(&mut c)?;
            match c.spawn() {
                Ok(mut child) => { std::thread::spawn(move || child.wait()); }
                Err(e) => tracing::warn!(program = %program, error = %e, measured = true, n_considered = 1,
                    verdict = "screens_desktop_session_failed", "[screens] the private desktop is up but its session did not start"),
            }
        }
        tracing::info!(x_display = %name, measured = true, n_considered = 1, verdict = "screens_desktop_started", "[screens] private desktop started");
        Ok((name, auth))
    }

    fn session_program() -> Option<(String, Vec<String>)> {
        if let Some(own) = std::env::var("AMUX_SCREENS_SESSION").ok().filter(|s| !s.trim().is_empty()) {
            return Some(("sh".into(), vec!["-c".into(), own]));
        }
        let found = ["startxfce4", "mate-session", "lxsession", "startlxqt", "openbox-session", "startfluxbox", "icewm-session", "x-terminal-emulator", "xterm"]
            .into_iter().find(|p| on_path(p))?;
        Some(if on_path("dbus-run-session") {
            ("dbus-run-session".into(), vec!["--".into(), found.into()])
        } else {
            (found.into(), vec![])
        })
    }

    fn valid_size(s: &str) -> bool {
        s.split_once('x').is_some_and(|(w, h)| [w, h].iter().all(|n| n.parse::<u32>().is_ok_and(|n| (320..=7680).contains(&n))))
    }

    fn cookie() -> Result<[u8; 16], String> {
        use std::io::Read;
        let mut c = [0u8; 16];
        std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut c)).map_err(|e| e.to_string())?;
        Ok(c)
    }

    /// One Xauthority record, for this display from any address.
    fn xauth_record(number: &str, cookie: &[u8; 16]) -> Vec<u8> {
        let mut out = 0xffffu16.to_be_bytes().to_vec();
        for part in [b"".as_slice(), number.as_bytes(), b"MIT-MAGIC-COOKIE-1", cookie] {
            out.extend_from_slice(&(part.len() as u16).to_be_bytes());
            out.extend_from_slice(part);
        }
        out
    }

    fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        crate::unheeded("preparing the private desktop", std::fs::remove_file(path));
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
            .and_then(|mut f| f.write_all(bytes))
            .map_err(|e| format!("could not write {}: {e}", path.display()))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_signed_in_desktop_is_read_from_a_programs_environment() {
            let e = environ(b"HOME=/h\0DISPLAY=:0\0XAUTHORITY=/run/a\0XDG_SESSION_TYPE=x11\0");
            assert_eq!(seat_from(&e), Some(Seat { display: ":0".into(), authority: Some("/run/a".into()), wayland: false }));
            assert!(seat_from(&environ(b"DISPLAY=:1\0WAYLAND_DISPLAY=wayland-0\0")).unwrap().wayland);
            assert_eq!(seat_from(&environ(b"DISPLAY=remote:10\0")), None, "a forwarded display is another computer's");
        }

        #[test]
        fn sizes_and_cookies() {
            assert!(valid_size("1920x1080") && !valid_size("1920x1080x24 -ac") && !valid_size("9x9"));
            let r = xauth_record("20", &[7; 16]);
            assert_eq!(&r[..8], &[0xff, 0xff, 0, 0, 0, 2, b'2', b'0']);
            assert_eq!(&r[r.len() - 16..], &[7; 16]);
        }
    }
}
