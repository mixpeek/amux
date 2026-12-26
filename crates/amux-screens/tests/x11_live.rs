//! A real private desktop, driven the way a viewer drives it. Linux only, and
//! only when asked for: AMUX_SCREENS_X11_TEST=1 (needs xvfb, xterm, xclip and
//! ffmpeg; docs/design/screens.md says how to run it from a Mac).
#![cfg(target_os = "linux")]

use amux_screens::{hosts, session, Input, Link, Msg, Screen};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "{what} did not happen within 8 seconds");
        std::thread::sleep(Duration::from_millis(30));
    }
}
fn key(s: &mut dyn Screen, k: &str, down: bool) {
    s.input(Input::Key { key: k.into(), down }).unwrap();
}

#[test]
fn a_private_desktop_is_seen_typed_into_and_kept() {
    if std::env::var("AMUX_SCREENS_X11_TEST").as_deref() != Ok("1") {
        eprintln!("skipped: AMUX_SCREENS_X11_TEST is not 1");
        return;
    }
    let home = std::env::temp_dir().join(format!("amux-screens-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let typed = home.join("typed.txt");
    std::env::set_var("AMUX_SCREENS_SESSION", format!("exec xterm -u8 -geometry 200x60+0+0 -e 'cat > {}'", typed.display()));
    let mut s = hosts::open(hosts::DESKTOP, &home).unwrap();
    assert_eq!(s.size(), (1920, 1200));

    // The pointer is this viewer's, and it has a shape.
    s.input(Input::Move { x: 0.25, y: 0.25 }).unwrap();
    let (x, y) = until("the pointer moving", || s.pointer().filter(|p| (p.0 - 0.25).abs() < 0.01));
    assert!((x - 0.25).abs() < 0.01 && (y - 0.25).abs() < 0.01);
    assert!(s.cursor().is_some_and(|c| c.rgba.len() == (c.w * c.h * 4) as usize));

    let mut px = vec![];
    until("the terminal being drawn", || {
        s.changed();
        s.grab(&mut px).unwrap();
        px.chunks_exact(4).step_by(97).any(|p| p[0] > 200).then_some(())
    });
    assert_eq!(px.len(), 1920 * 1200 * 4);

    // A still screen costs nothing; a typed letter is a change.
    until("the screen going still", || {
        let still = (0..6).all(|_| {
            std::thread::sleep(Duration::from_millis(20));
            !s.changed()
        });
        still.then_some(())
    });
    s.input(Input::Text("Hello, wörld € ~{42}".into())).unwrap();
    until("a change after typing", || s.changed().then_some(()));

    // A real keyboard: Shift is its own key, and what went down comes up.
    key(&mut *s, "Shift", true);
    key(&mut *s, "A", true);
    key(&mut *s, "A", false);
    key(&mut *s, "Shift", false);
    key(&mut *s, "b", true);
    key(&mut *s, "b", false);
    // A symbol whose Shift was never sent on its own.
    key(&mut *s, "\"", true);
    key(&mut *s, "\"", false);
    key(&mut *s, "Enter", true);
    key(&mut *s, "Enter", false);
    let got = until("the line arriving", || std::fs::read_to_string(&typed).ok().filter(|t| t.ends_with('\n')));
    assert_eq!(got, "Hello, wörld € ~{42}Ab\"\n");

    // The clipboard, both ways, with another program at the other end.
    let read_state = || -> serde_json::Value { serde_json::from_slice(&std::fs::read(home.join("screens/desktop.json")).unwrap()).unwrap() };
    let state = read_state();
    let env = [("DISPLAY", state["display"].as_str().unwrap()), ("XAUTHORITY", state["authority"].as_str().unwrap())];
    s.set_clipboard("from the phone ✓".into());
    let mut paste = Command::new("xclip").args(["-o", "-selection", "clipboard"]).envs(env).stdout(Stdio::piped()).spawn().unwrap();
    until("the paste being answered", || {
        s.clipboard();
        paste.try_wait().unwrap()
    });
    assert_eq!(String::from_utf8(paste.wait_with_output().unwrap().stdout).unwrap(), "from the phone ✓");
    let mut copy = Command::new("xclip").args(["-i", "-selection", "clipboard"]).envs(env).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
    std::io::Write::write_all(&mut copy.stdin.take().unwrap(), "from the desktop".as_bytes()).unwrap();
    assert!(copy.wait().unwrap().success()); // it keeps the copy from a child of its own
    assert_eq!(until("the copy arriving", || s.clipboard()), "from the desktop");

    // Without the cookie nobody else on the machine can open it.
    let stranger = Command::new("xclip").args(["-o", "-selection", "clipboard"]).env("DISPLAY", env[0].1).env("XAUTHORITY", "/dev/null").output().unwrap();
    assert!(!stranger.status.success());

    // Closed and opened again, it is the same desktop with the same things in it.
    drop(s);
    let again = hosts::open(hosts::DESKTOP, &home).unwrap();
    assert_eq!(read_state()["pid"], state["pid"]);

    // And a whole session over it: pictures come, in the size asked for.
    let (to_host, rx) = tokio::sync::mpsc::channel(64);
    let (tx, mut from_host) = tokio::sync::mpsc::channel(64);
    let run = std::thread::spawn(move || session::run(again, Link { tx, rx }));
    to_host.blocking_send(Msg::Text(r#"{"t":"start","w":960,"h":600,"kbps":4000,"win":4}"#.into())).unwrap();
    let (mut config, mut pictures) = (String::new(), 0);
    until("pictures", || {
        while let Ok(m) = from_host.try_recv() {
            match m {
                Msg::Text(t) if t.contains("\"config\"") => config = t,
                Msg::Bin(_) => pictures += 1,
                _ => {}
            }
        }
        (pictures > 0).then_some(())
    });
    assert!(config.contains("\"w\":960") && config.contains("\"h\":600"), "{config}");
    drop(to_host);
    assert_eq!(run.join().unwrap().why, "viewer closed");
    // SAFETY: the pid is the X server this test started.
    unsafe { libc::kill(state["pid"].as_i64().unwrap() as i32, libc::SIGTERM) };
    let _ = std::fs::remove_dir_all(&home);
}
