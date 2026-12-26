//! A terminal's program replaced while its worker prints, is typed to and is read.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct Set { root: PathBuf, dir: PathBuf, tmux: PathBuf }

impl Set {
    fn new(name: &str) -> Set {
        let root = PathBuf::from(format!("/tmp/rmux-h{}-{name}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let tmux = root.join("tmux");
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_rmux"), &tmux).unwrap();
        let dir = root.join(format!("tmux-{}/default.rmux", unsafe { libc::getuid() }));
        Set { root, dir, tmux }
    }
    fn sh(&self, args: &[&str]) {
        let o = Command::new(&self.tmux).env("TMUX_TMPDIR", &self.root).env_remove("RMUX_DIR").env_remove("TMUX_PANE").args(args).output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }
    fn ask(&self, name: &str, args: &[&str]) -> String {
        let (code, b) = rmux::call(&self.dir, name, args, Duration::from_secs(10)).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        let s = String::from_utf8_lossy(&b).into_owned();
        assert_eq!(code, 0, "{args:?}: {s}");
        s
    }
    fn text(&self, name: &str) -> String { self.ask(name, &["capture-pane", "-p", "-J", "-S", "-"]) }
    fn see(&self, name: &str, what: &str) -> String {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let s = self.text(name);
            if s.contains(what) { return s }
            assert!(Instant::now() < end, "never showed {what:?}:\n{s}");
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    /// The same program, as another build.
    fn build(&self, n: u64) -> PathBuf {
        let p = self.root.join(format!("build-{n}"));
        std::fs::copy(env!("CARGO_BIN_EXE_rmux"), &p).unwrap();
        std::fs::File::options().write(true).open(&p).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000 + n)).unwrap();
        p
    }
    fn update(&self, name: &str, exe: &Path) -> (u8, String) {
        let (c, b) = rmux::update(&self.dir, name, exe).unwrap();
        (c, String::from_utf8_lossy(&b).into_owned())
    }
}

impl Drop for Set {
    fn drop(&mut self) {
        let _ = Command::new(&self.tmux).env("TMUX_TMPDIR", &self.root).args(["kill-server"]).output();
        std::thread::sleep(Duration::from_millis(200));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn nothing_printed_typed_or_asked_is_lost_while_the_program_is_replaced() {
    let t = Set::new("busy");
    let log = t.root.join("w.log");
    // Prints without a pause, and says every line it is given.
    t.sh(&["new-session", "-d", "-s", "w", "-x", "80", "-y", "24", "/bin/sh", "-c",
        "stty -echo; (i=0; while [ $i -lt 20000 ]; do i=$((i+1)); echo \"n$i.\"; [ $((i % 20)) = 0 ] && sleep 0.01; done; echo all-printed) & while read l; do echo \"got:$l.\"; done"]);
    t.see("w", "n1.");
    t.ask("w", &["pipe-pane", "-o", &format!("amux-log 0 0 50 '{}'", log.display())]);
    let (pid, host) = (t.ask("w", &["display-message", "#{pane_pid}"]), t.ask("w", &["display-message", "#{pid}"]));
    let builds = [t.build(1), t.build(2)];
    let (stop, asked) = (AtomicBool::new(false), AtomicUsize::new(0));
    let (mut done, mut slowest, mut typed) = (0, Duration::ZERO, 0);
    std::thread::scope(|s| {
        // A failure below ends the others too, so it is reported and not waited on.
        struct End<'a>(&'a AtomicBool);
        impl Drop for End<'_> { fn drop(&mut self) { self.0.store(true, Ordering::Relaxed); } }
        let _end = End(&stop);
        // Readers that keep one connection open, and ones that make a new one each time.
        for keep in [true, false] {
            let (t, stop, asked) = (&t, &stop, &asked);
            s.spawn(move || {
                let mut c = std::os::unix::net::UnixStream::connect(rmux::socket(&t.dir, "w")).unwrap();
                while !stop.load(Ordering::Relaxed) {
                    if keep {
                        rmux::wire::send(&mut c, 0, b"display-message\0#{session_name}").unwrap();
                        assert_eq!(rmux::wire::recv(&mut c).expect("an open connection goes on").1, b"w\n");
                    } else { assert_eq!(t.ask("w", &["display-message", "#{session_name}"]), "w\n"); }
                    asked.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        let typing = s.spawn(|| {
            let mut n = 0;
            while !stop.load(Ordering::Relaxed) {
                n += 1;
                t.ask("w", &["send-keys", "-l", &format!("k{n}\n")]);
                std::thread::sleep(Duration::from_millis(3));
            }
            n
        });
        for i in 0..25 {
            let at = Instant::now();
            let (code, said) = t.update("w", &builds[i % 2]);
            assert_eq!(code, 0, "update {i}: {said}");
            slowest = slowest.max(at.elapsed());
            assert_eq!(said, rmux::handover::build(&builds[i % 2]).unwrap(), "it says which program it is now");
            assert_eq!(t.ask("w", &["display-message", "#{host_build}"]).trim(), said);
            done += 1;
        }
        stop.store(true, Ordering::Relaxed);
        typed = typing.join().unwrap();
    });
    assert_eq!((t.ask("w", &["display-message", "#{pane_pid}"]), t.ask("w", &["display-message", "#{pid}"])), (pid, host), "the same worker, the same process");
    t.see("w", "all-printed");
    let all = t.see("w", &format!("got:k{typed}."));
    for i in 1..=20000 { assert_eq!(all.matches(&format!("n{i}.")).count(), 1, "line {i}"); }
    for i in 1..=typed { assert_eq!(all.matches(&format!("got:k{i}.")).count(), 1, "typed {i} of {typed}"); }
    // The log is written by whichever program it is at the time.
    std::thread::sleep(Duration::from_millis(400));
    let kept = std::fs::read_to_string(&log).unwrap();
    for i in 1..=typed { assert_eq!(kept.matches(&format!("got:k{i}.")).count(), 1, "in the log: typed {i} of {typed}"); }
    println!("{done} updates, slowest {slowest:?}, {typed} lines typed, {} questions", asked.load(Ordering::Relaxed));
    assert_eq!(std::fs::read_dir(&t.dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains("live")).count(), 0, "nothing is left on disk");
}

#[test]
fn a_program_that_cannot_take_over_is_never_switched_to() {
    let t = Set::new("bad");
    t.sh(&["new-session", "-d", "-s", "w", "/bin/sh"]);
    t.ask("w", &["send-keys", "-l", "echo here-$((1+1))\n"]);
    t.see("w", "here-2");
    let was = t.ask("w", &["display-message", "#{host_build} #{pane_pid}"]);
    let junk = t.root.join("junk");
    std::fs::write(&junk, "not a program").unwrap();
    for bad in [Path::new("/usr/bin/true"), Path::new("/usr/bin/false"), Path::new("/nowhere"), &junk] {
        assert_ne!(t.update("w", bad).0, 0, "{}", bad.display());
        assert_eq!(t.ask("w", &["display-message", "#{host_build} #{pane_pid}"]), was, "{}", bad.display());
    }
    t.ask("w", &["send-keys", "-l", "echo still-$((2+2))\n"]);
    t.see("w", "still-4");
    // And the program that ends after one is noticed by the new one.
    assert_eq!(t.update("w", &t.build(3)).0, 0);
    t.ask("w", &["send-keys", "-l", "exit\n"]);
    let end = Instant::now() + Duration::from_secs(10);
    while rmux::socket(&t.dir, "w").exists() { assert!(Instant::now() < end, "its end was missed"); std::thread::sleep(Duration::from_millis(20)); }
}

#[test]
fn a_full_screen_program_and_a_dead_one_keep_their_picture() {
    let t = Set::new("full");
    t.sh(&["new-session", "-d", "-s", "w", "-x", "60", "-y", "12", "/bin/sh", "-c",
        "echo before; printf '\\033[?1049h\\033[?2004h\\033[?25l\\033[4;7H\\033[1;31mpicture\\033[m\\033[38;2;1;'; sleep 2; printf '2;3mrest'; read x; printf '\\033[?1049l'; exit 3"]);
    t.ask("w", &["set-option", "remain-on-exit", "on"]);
    t.see("w", "picture");
    let look = || (t.ask("w", &["capture-pane", "-p", "-e"]), t.ask("w", &["display-message", "#{alternate_on} #{cursor_x},#{cursor_y} #{bracket_paste_flag} #{pane_width}x#{pane_height}"]));
    let was = look();
    // In the middle of a colour: the other half comes after.
    assert_eq!(t.update("w", &t.build(1)).0, 0);
    assert_eq!(look(), was);
    t.see("w", "picturerest");
    assert!(look().0.contains("38;2;1;2;3"), "{:?}", look().0);
    t.ask("w", &["send-keys", "-l", "\n"]);
    let end = Instant::now() + Duration::from_secs(10);
    while t.ask("w", &["display-message", "#{pane_dead}"]).trim() != "1" { assert!(Instant::now() < end); std::thread::sleep(Duration::from_millis(20)); }
    assert_eq!(t.update("w", &t.build(2)).0, 0);
    assert_eq!(t.ask("w", &["display-message", "#{pane_dead} #{pane_dead_status}"]).trim(), "1 3");
    assert!(t.text("w").contains("before"));
}

/// What a program asks its terminal is answered by one host or by the next.
#[test]
fn questions_are_answered_across_a_change_and_one_that_reads_none_is_no_obstacle() {
    let t = Set::new("asks");
    // Stands still for good if one answer is lost.
    let enough = t.root.join("enough");
    t.sh(&["new-session", "-d", "-s", "w", "/bin/bash", "-c",
        &format!("stty raw -echo; until [ -e '{}' ]; do printf '\\033[6n'; IFS= read -r -d R a; done; printf 'all-answered'; exec sleep 100", enough.display())]);
    let builds = [t.build(1), t.build(2)];
    for n in 0..12 { assert_eq!(t.update("w", &builds[n % 2]).0, 0, "change {n}"); }
    std::fs::write(&enough, "").unwrap();
    t.see("w", "all-answered");
    t.sh(&["new-session", "-d", "-s", "deaf", "/bin/bash", "-c", "stty raw -echo; for i in {1..50000}; do printf '\\033[6n'; done; printf 'asked-all'; exec sleep 100"]);
    t.see("deaf", "asked-all");
    assert_eq!(t.update("deaf", &builds[0]), (0, rmux::handover::build(&builds[0]).unwrap()));
    t.see("deaf", "asked-all");
}

/// A socket made again after something deleted it goes on to the next program, which
/// makes one again itself, and says so under the terminal's name.
#[test]
fn a_socket_that_was_made_again_goes_on_to_the_next_program() {
    let t = Set::new("sock");
    t.sh(&["new-session", "-d", "-s", "w", "exec cat"]);
    let restored = || std::fs::read_to_string(t.dir.join("rmux.log")).unwrap_or_default().lines().filter(|l| l.contains("terminal=w ") && l.contains("terminal_files_restored")).count();
    for n in 1..=2 {
        std::fs::remove_file(rmux::socket(&t.dir, "w")).unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        while restored() < n { assert!(Instant::now() < end, "not made again after {} changes", n - 1); std::thread::sleep(Duration::from_millis(50)); }
        assert_eq!(t.update("w", &t.build(n as u64)).0, 0);
        t.ask("w", &["send-keys", "-l", &format!("line-{n}\n")]);
        t.see("w", &format!("line-{n}"));
    }
}
