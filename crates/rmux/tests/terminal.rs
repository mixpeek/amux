//! The program as amux runs it: a link named `tmux`, real processes, a folder of
//! its own. Runs on macOS (launchd jobs) and Linux.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

struct Set { dir: PathBuf, tmux: PathBuf }

impl Set {
    fn new(name: &str) -> Set {
        let dir = PathBuf::from(format!("/tmp/rmux-t{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tmux = dir.join("tmux");
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_rmux"), &tmux).unwrap();
        Set { dir, tmux }
    }
    fn out(&self, args: &[&str]) -> Output {
        Command::new(&self.tmux).env("TMUX_TMPDIR", &self.dir).env_remove("RMUX_DIR").env_remove("TMUX_PANE").args(args).output().unwrap()
    }
    fn ok(&self, args: &[&str]) -> String {
        let o = self.out(args);
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap()
    }
    fn see(&self, name: &str, what: &str) -> String {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let s = String::from_utf8_lossy(&self.out(&["capture-pane", "-p", "-S", "-", "-t", &format!("={name}:")]).stdout).into_owned();
            if s.contains(what) { return s }
            assert!(Instant::now() < until, "{name} never showed {what:?}:\n{s}");
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    fn until(&self, what: &str, f: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !f() { assert!(Instant::now() < end, "waited 20 s for {what}"); std::thread::sleep(Duration::from_millis(30)); }
    }
    fn fmt(&self, name: &str, f: &str) -> String { self.ok(&["display-message", "-p", "-t", &format!("={name}:"), f]).trim().to_string() }
    fn folder(&self) -> PathBuf { self.dir.join(format!("tmux-{}/default.rmux", unsafe { libc::getuid() })) }
    fn files(&self, ext: &str) -> usize {
        std::fs::read_dir(self.folder()).into_iter().flatten().flatten().filter(|e| e.path().extension().is_some_and(|x| x == ext)).count()
    }
}

impl Drop for Set {
    fn drop(&mut self) {
        self.out(&["kill-server"]);
        std::thread::sleep(Duration::from_millis(200));
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn gone(pid: &str) -> bool {
    (0..200).any(|_| { std::thread::sleep(Duration::from_millis(20)); !rmux::alive(pid.parse().unwrap()) })
}

/// Under load a terminal can miss the 2 s a list waits. It was left out with exit 0, and
/// amux read a running worker as stopped (2026-12-26). A paused process is that, on demand.
#[test]
fn a_terminal_too_slow_to_answer_is_still_listed_as_running() {
    let t = Set::new("slow");
    for n in ["quick", "slow"] { t.ok(&["new-session", "-d", "-s", n, "/bin/sh"]); }
    let env: rmux::front::Env = [("TMUX_TMPDIR".to_string(), t.dir.to_string_lossy().into_owned())].into();
    // The server asks from one process that stays, so it can remember.
    let ask = |f: &str| {
        let o = rmux::front::run(&["list-sessions".into(), "-F".into(), f.into()], &env, &mut Vec::new);
        String::from_utf8(o.out).unwrap()
    };
    let before = ask("#{session_name} #{session_created} #{pane_pid}");
    assert_eq!(before.lines().count(), 2, "{before}");
    let pid = rmux::pid(&t.folder(), "slow").unwrap();
    // SAFETY: pauses and resumes this test's own process.
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    let names = t.ok(&["list-sessions", "-F", "#{session_name}"]);
    let again = ask("#{session_name} #{session_created} #{pane_pid}");
    let has = t.out(&["has-session", "-t", "=slow"]).status.success();
    let not = t.out(&["has-session", "-t", "=nobody"]).status.success();
    unsafe { libc::kill(pid, libc::SIGCONT) };
    assert_eq!(names, "quick\nslow\n");
    assert_eq!(again, before, "the last answer stands in");
    assert!(has && !not, "a slow one exists, one that never was does not");
    unsafe { libc::kill(pid, libc::SIGKILL) };
    t.until("a dead terminal to leave the list", || ask("#{session_name} #{session_created} #{pane_pid}").lines().count() == 1);
}

/// tmux's three names for one set of terminals are one set here too, and so is `$TMUX`.
#[test]
fn a_label_a_folder_and_a_socket_path_name_the_same_terminals() {
    let t = Set::new("s");
    t.ok(&["new-session", "-d", "-s", "one", "/bin/sh"]);
    let path = t.dir.join(format!("tmux-{}/default", unsafe { libc::getuid() }));
    for name in [["-S", path.to_str().unwrap()], ["-L", "default"]] {
        assert_eq!(t.ok(&[&name[..], &["list-sessions", "-F", "#{session_name}"]].concat()).trim(), "one", "{name:?}");
    }
    t.ok(&["send-keys", "-t", "=one:", "-l", "echo \"at:${TMUX%%,*}:\""]);
    t.ok(&["send-keys", "-t", "=one:", "Enter"]);
    let s = t.see("one", "at:/");
    let own = s.split("at:").find(|p| p.starts_with('/')).unwrap().split(':').next().unwrap().replace(['\n', '\r'], "");
    assert_eq!(t.ok(&["-S", &own, "list-sessions", "-F", "#{session_name}"]).trim(), "one", "{own}");
    assert!(!t.out(&["-L", "other", "has-session", "-t", "=one"]).status.success(), "another label is another set");
}

#[test]
fn keys_text_size_and_the_end_of_a_program() {
    let t = Set::new("a");
    t.ok(&["new-session", "-d", "-s", "amux-w", "-x", "100", "-y", "20", "-c", "/usr", "-e", "MINE=yes", "/bin/sh"]);
    t.ok(&["send-keys", "-t", "=amux-w:", "-l", "echo \"$MINE:$(pwd):$((40+2))\"; stty size"]);
    t.ok(&["send-keys", "-t", "=amux-w:", "Enter"]);
    t.see("amux-w", "yes:/usr:42");
    t.see("amux-w", "20 100");
    t.ok(&["resize-window", "-t", "=amux-w:", "-x", "120", "-y", "30"]);
    assert_eq!(t.fmt("amux-w", "#{window_width}x#{window_height} #{window-size}"), "120x30 manual");
    assert!(!t.out(&["has-session", "-t", "=amux"]).status.success(), "a prefix is another name");
    assert!(!t.out(&["send-keys", "-t", "=amux-w", "x"]).status.success(), "tmux wants a pane here, and so did our callers");
    assert!(!t.out(&["new-session", "-d", "-s", "amux-w", "true"]).status.success(), "a name is taken once");
    let pid = t.fmt("amux-w", "#{pane_pid}");
    t.ok(&["kill-session", "-t", "=amux-w"]);
    assert!(!t.out(&["has-session", "-t", "=amux-w"]).status.success());
    assert!(gone(&pid));
}

#[test]
fn a_terminal_lists_its_own_variables_and_its_pane_survives_a_rename() {
    let t = Set::new("b");
    t.ok(&["new-session", "-d", "-s", "one", "-e", "A=1", "exec sleep 60"]);
    t.ok(&["set-environment", "-t", "=one", "B", "it's"]);
    assert_eq!(t.ok(&["show-environment", "-t", "=one"]), "A=1\nB=it's\n", "never what it inherited");
    let pane = t.fmt("one", "#{pane_id}");
    t.ok(&["rename-session", "-t", "=one", "two"]);
    assert_eq!(t.ok(&["display-message", "-p", "-t", &pane, "#S"]).trim(), "two");
}

#[test]
fn asleep_it_has_no_process_and_wakes_under_its_own_text() {
    let t = Set::new("c");
    t.ok(&["new-session", "-d", "-s", "n", "-x", "80", "-y", "10", "/bin/sh"]);
    t.ok(&["send-keys", "-t", "=n:", "seq 1 60; echo last", "Enter"]);
    t.see("n", "\nlast");
    t.ok(&["send-keys", "-t", "=n:", "sleep 60", "Enter"]);
    t.until("sleep to start", || t.fmt("n", "#{pane_current_command}") == "sleep");
    assert!(!t.out(&["sleep-session", "-t", "=n"]).status.success(), "not while something runs");
    t.ok(&["send-keys", "-t", "=n:", "C-c"]);
    t.ok(&["send-keys", "-t", "=n:", "echo idle-again", "Enter"]);
    t.see("n", "\nidle-again");
    t.until("the shell to be alone", || t.fmt("n", "#{pane_current_command}") != "sleep");
    std::thread::sleep(Duration::from_millis(300)); // its prompt
    let (host, before) = (t.fmt("n", "#{pid}"), t.ok(&["capture-pane", "-p", "-e", "-S", "-", "-t", "=n:"]));
    t.ok(&["sleep-session", "-t", "=n"]);
    assert!(gone(&host));
    assert_eq!(t.ok(&["capture-pane", "-p", "-e", "-S", "-", "-t", "=n:"]), before);
    assert!(!t.out(&["has-session", "-t", "=n"]).status.success(), "nothing runs, so nothing is listed");
    t.ok(&["new-session", "-d", "-s", "n", "-x", "80", "-y", "10", "echo awake; exec sleep 60"]);
    let s = t.see("n", "awake");
    assert!(s.find("\n60\n").unwrap() < s.find("awake").unwrap(), "{s}");
    assert_eq!(t.files("nap"), 0);
}

#[test]
fn a_killed_terminal_is_named_and_the_others_go_on() {
    let t = Set::new("d");
    for n in ["x", "y"] { t.ok(&["new-session", "-d", "-s", n, "exec sleep 60"]); }
    // SAFETY: kills the process this test started.
    unsafe { libc::kill(t.fmt("x", "#{pid}").parse().unwrap(), libc::SIGKILL) };
    std::thread::sleep(Duration::from_millis(300));
    let dir: &Path = &t.folder();
    assert_eq!(rmux::crashed(dir), ["x"]);
    assert_eq!(t.ok(&["list-sessions", "-F", "#{session_name}"]), "y\n");
    t.ok(&["new-session", "-d", "-s", "x", "exec sleep 60"]);
    assert!(rmux::crashed(dir).is_empty());
}

fn runs(pid: &str) -> bool { unsafe { libc::kill(pid.parse().unwrap(), 0) == 0 } }

#[test]
fn deleting_its_files_does_not_end_a_worker_or_hide_it() {
    let t = Set::new("e");
    // Workers' own folder, in a home of its own: the one place a terminal puts back.
    let user = t.dir.join("u");
    let home = user.join(".amux");
    let folder = home.join("run/rmux");
    std::fs::create_dir_all(&home).unwrap();
    let out = |args: &[&str]| Command::new(&t.tmux).env("HOME", &user).env("RMUX_OLD_SOCKET", user.join("none")).env_remove("AMUX_HOME").env_remove("TMUX").env_remove("TMUX_TMPDIR").env_remove("RMUX_DIR").env_remove("TMUX_PANE").args(args).output().unwrap();
    let text = |args: &[&str]| String::from_utf8_lossy(&out(args).stdout).trim().to_string();
    let o = out(&["new-session", "-d", "-s", "w", "-x", "80", "-y", "10", "echo here; exec sleep 300"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let pid = text(&["display-message", "-p", "-t", "=w:", "#{pane_pid}"]);
    let back = || out(&["has-session", "-t", "=w"]).status.success();
    std::fs::remove_file(folder.join("w.sock")).unwrap();
    assert!(!back(), "the test took the way in");
    t.until("the socket to come back", back);
    std::fs::remove_dir_all(home.join("run")).unwrap();
    t.until("the folder to come back", back);
    assert_eq!(text(&["display-message", "-p", "-t", "=w:", "#{pane_pid}"]), pid, "the same program all along");
    assert!(text(&["capture-pane", "-p", "-t", "=w:"]).contains("here"));
    assert_eq!(text(&["list-sessions", "-F", "#{session_name}"]), "w");
    // Its home gone too, it is a test that is over: nothing is left running.
    std::fs::remove_dir_all(&user).unwrap();
    t.until("it to end with its home", || !runs(&pid));
}

#[test]
fn a_program_that_never_reads_its_input_stops_neither_itself_nor_its_terminal() {
    let t = Set::new("f");
    // Asks where the cursor is 50,000 times and reads no answer.
    let ask = "stty raw -echo; i=0; while [ $i -lt 1000 ]; do printf '\\033[6n%.0s' 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37 38 39 40 41 42 43 44 45 46 47 48 49 50; i=$((i+1)); done; echo asked-all; exec sleep 300";
    t.ok(&["new-session", "-d", "-s", "w", "-x", "80", "-y", "10", ask]);
    t.see("w", "asked-all");
    // Keys for it are refused in time, and the refusal is heard: a sender that hears
    // nothing sends again, and the program gets both.
    // In parts: Linux takes at most 128 KB in one argument, and holds some of it unread.
    let part = "x".repeat(100_000);
    let (o, took) = (0..5).find_map(|_| {
        let from = Instant::now();
        let o = t.out(&["send-keys", "-t", "=w:", "-l", &part]);
        (!o.status.success()).then(|| (o, from.elapsed()))
    }).expect("keys nobody reads were taken five times");
    assert!(took < Duration::from_secs(10), "{:?} after {took:?}", o.status);
    assert!(String::from_utf8_lossy(&o.stderr).contains("not reading"), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(t.ok(&["capture-pane", "-p", "-t", "=w:"]).contains("asked-all"));
}

#[test]
fn a_long_paste_arrives_whole() {
    let t = Set::new("g");
    let got = t.dir.join("got");
    t.ok(&["new-session", "-d", "-s", "w", &format!("stty raw -echo; echo ready; head -c 400000 > {0}.part; mv {0}.part {0}; exec sleep 300", got.display())]);
    t.see("w", "ready");
    let text: String = (0..50_000).map(|i| format!("{i:07},")).collect();
    for part in text.as_bytes().chunks(100_000) { t.ok(&["send-keys", "-t", "=w:", "-l", std::str::from_utf8(part).unwrap()]); }
    t.until("all of it", || got.exists());
    assert!(std::fs::read_to_string(&got).unwrap() == text, "changed on the way");
}

#[test]
fn why_a_terminal_ended_is_written_down() {
    let t = Set::new("h");
    t.ok(&["new-session", "-d", "-s", "code", "sleep 1; exit 7"]);
    t.ok(&["new-session", "-d", "-s", "sig", "sleep 1; kill -9 $$"]);
    t.ok(&["new-session", "-d", "-s", "asked", "exec sleep 300"]);
    t.ok(&["kill-session", "-t", "=asked"]);
    let log = || std::fs::read_to_string(t.folder().join("rmux.log")).unwrap_or_default();
    for (name, why) in [("code", "program_ended code=7"), ("sig", "program_ended signal=9"), ("asked", "terminal_closed")] {
        t.until(why, || log().lines().any(|l| l.contains(&format!("terminal={name} ")) && l.contains(why)));
    }
}

#[test]
fn many_callers_at_once_while_it_prints() {
    let t = Set::new("i");
    t.ok(&["new-session", "-d", "-s", "w", "-x", "120", "-y", "30", "while :; do echo the quick brown fox jumps over the lazy dog; done"]);
    let slowest = std::thread::scope(|s| {
        let all: Vec<_> = (0..8).map(|_| s.spawn(|| (0..15).map(|_| {
            let from = Instant::now();
            t.ok(&["capture-pane", "-p", "-t", "=w:"]);
            t.ok(&["send-keys", "-t", "=w:", "-l", "x"]);
            from.elapsed()
        }).max().unwrap())).collect();
        all.into_iter().map(|h| h.join().unwrap()).max().unwrap()
    });
    assert!(slowest < Duration::from_secs(8), "{slowest:?}");
}

/// A CLI under a shell is in a group of its own. One that takes no notice of a hangup
/// (Codex) ends with its terminal all the same; a job left in the background does not.
#[test]
fn what_runs_in_front_ends_with_its_terminal_and_the_background_goes_on() {
    let t = Set::new("front");
    let deaf = t.dir.join("deaf");
    std::fs::write(&deaf, "trap '' HUP TERM\necho $$ > \"$1\"\nwhile :; do sleep 0.2; done\n").unwrap();
    for (i, how) in [&["kill-session", "-t", "=w0"][..], &["respawn-pane", "-k", "-t", "=w1:"]].iter().enumerate() {
        let name = format!("w{i}");
        t.ok(&["new-session", "-d", "-s", &name, "/bin/bash", "--norc", "-i"]);
        let file = |k: &str| t.dir.join(format!("{k}{i}"));
        t.ok(&["send-keys", "-t", &format!("={name}:"), "-l", &format!("nohup sh '{0}' '{1}' >/dev/null 2>&1 & sh '{0}' '{2}'", deaf.display(), file("back").display(), file("front").display())]);
        t.ok(&["send-keys", "-t", &format!("={name}:"), "Enter"]);
        let pid = |k: &str| { let f = file(k); t.until(k, || std::fs::read_to_string(&f).is_ok_and(|s| s.ends_with('\n'))); std::fs::read_to_string(f).unwrap().trim().to_string() };
        let (front, back) = (pid("front"), pid("back"));
        t.ok(how);
        assert!(gone(&front), "{how:?}: the program in front outlived its terminal");
        assert!(rmux::alive(back.parse().unwrap()), "{how:?}: a background job was ended");
        if how[0] == "respawn-pane" {
            t.ok(&["send-keys", "-t", &format!("={name}:"), "-l", "echo again-$((1+2))"]);
            t.ok(&["send-keys", "-t", &format!("={name}:"), "Enter"]);
            t.see(&name, "again-3");
        }
        // SAFETY: ends this test's own process.
        unsafe { libc::kill(back.parse().unwrap(), libc::SIGKILL) };
    }
}

/// With no `SHELL` (a service, a container) a terminal uses the account's own, as tmux does:
/// what is typed in it is the shell's own child, and ending that leaves the shell.
#[test]
fn without_a_shell_in_the_environment_the_accounts_own_is_used() {
    let t = Set::new("noshell");
    let o = Command::new(&t.tmux).env("TMUX_TMPDIR", &t.dir).env_remove("RMUX_DIR").env_remove("TMUX_PANE").env_remove("SHELL")
        .args(["new-session", "-d", "-s", "w", "/bin/bash --norc"]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    t.ok(&["send-keys", "-t", "=w:", "-l", "echo shell:$SHELL:; sleep 100"]);
    t.ok(&["send-keys", "-t", "=w:", "Enter"]);
    let s = t.see("w", "shell:/");
    assert!(!s.contains("shell:/bin/sh:") || std::fs::read_to_string("/etc/passwd").is_ok_and(|p| p.contains("/bin/sh")), "{s}");
    let pid = t.fmt("w", "#{pane_pid}");
    let kids = || String::from_utf8(Command::new("pgrep").args(["-P", &pid]).output().unwrap().stdout).unwrap();
    t.until("the program", || !kids().trim().is_empty());
    Command::new("pkill").args(["-9", "-P", &pid]).status().unwrap();
    t.ok(&["send-keys", "-t", "=w:", "-l", "echo back-$((2+3))"]);
    t.ok(&["send-keys", "-t", "=w:", "Enter"]);
    t.see("w", "back-5");
}
