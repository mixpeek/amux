//! Amux.app: the name macOS shows when a worker needs a permission.
//!
//! macOS (TCC) gives a permission to the "responsible process". For a worker
//! that is its terminal (`rmux-host`) or its tool host, both launchd jobs that
//! run `~/.amux/bin/amux-tool-runner` (`tool_host::install_program`). A bare
//! program is shown by its file name, so the owner saw "amux-tool-runner" in
//! every prompt and had to add that file to Full Disk Access by hand (owner,
//! 2026-12-26: "it should just be Amux", "I dont want to add shit manually in
//! Mac").
//!
//! So the runner is also installed as the main program of a small app bundle,
//! `~/.amux/bin/Amux.app` (name Amux, id [`BUNDLE_ID`], no Dock icon), signed
//! with the same stable `amux-dev` identity the deploy signs the server with,
//! so a grant survives every rebuild. Terminals and tool hosts run from it, and
//! every prompt and every row in System Settings reads "Amux".
//!
//! The same program answers `mac-permissions check|request <id>`. The server
//! starts it through LaunchServices (`open -n -g -a Amux.app`), so the check
//! measures Amux's own grants and a request's prompt is Amux's
//! (`api/mac_permissions.rs`). Nothing here prompts during a check.
//!
//! Off switch: `AMUX_MAC_APP_BUNDLE=0` in server.env keeps the bare runner.
//! Any failure to build, sign or verify the bundle also keeps it, and says so
//! (`verdict=mac_app_bundle_failed`).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const BUNDLE_ID: &str = "com.amux.workers";
pub const NAME: &str = "Amux";
pub const MAC_APP_KEY: &str = "AMUX_MAC_APP_BUNDLE";
/// Raise this when the Info.plist or the layout changes.
const FORMAT: u32 = 1;
const PROGRAM: &str = "amux-tool-runner";

pub fn bundle_dir(home: &Path) -> PathBuf {
    home.join("bin").join(format!("{NAME}.app"))
}

pub fn bundle_exe(home: &Path) -> PathBuf {
    bundle_dir(home).join("Contents").join("MacOS").join(PROGRAM)
}

fn stamp_path(home: &Path) -> PathBuf {
    home.join("bin").join(format!(".{NAME}.app.source"))
}

/// Whether `exe` runs from inside an Amux.app bundle.
pub fn in_bundle(exe: &Path) -> bool {
    exe.to_string_lossy().contains(&format!("/{NAME}.app/Contents/MacOS/"))
}

/// What the bundle was built from, and how it was signed, when it is current
/// for `runner`. None when it is missing or stale.
pub fn current(home: &Path, runner: &Path) -> Option<String> {
    let stamp = std::fs::read_to_string(stamp_path(home)).ok()?;
    let (key, signed) = stamp.trim().split_once(' ').map(|(k, s)| (k.to_string(), s.to_string()))?;
    (key == source_key(runner)? && bundle_exe(home).is_file()).then_some(signed)
}

/// The bundle's program when it is current and the switch is not off, with
/// no build: for callers that only link to the program.
pub fn current_program(home: &Path, runner: &Path) -> Option<PathBuf> {
    (cfg!(target_os = "macos") && !disabled_by_switch() && current(home, runner).is_some()).then(|| bundle_exe(home))
}

fn source_key(runner: &Path) -> Option<String> {
    let m = std::fs::metadata(runner).ok()?;
    let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(format!("v{FORMAT}:{}:{}", m.len(), t.as_nanos()))
}

fn disabled_by_switch() -> bool {
    std::env::var(MAC_APP_KEY).is_ok_and(|v| matches!(v.trim(), "0" | "false" | "off" | "no"))
}

/// The program terminals and tool hosts should run: the bundle's copy of
/// `runner`, built now if it is not current. None keeps the bare runner.
pub fn program_for(home: &Path, runner: &Path) -> Option<PathBuf> {
    if !cfg!(target_os = "macos") || disabled_by_switch() {
        return None;
    }
    // A cargo test's binary is not the fleet's, and signing it would touch the
    // keychain from a test. `AMUX_MAC_APP_BUNDLE=1` asks for it anyway.
    let exe = std::env::current_exe().ok()?;
    let explicit = std::env::var(MAC_APP_KEY).is_ok_and(|v| v.trim() == "1");
    if !explicit && exe.components().any(|c| c.as_os_str() == "deps") {
        return None;
    }
    if current(home, runner).is_some() {
        return Some(bundle_exe(home));
    }
    match build(home, runner) {
        Ok(signed) => {
            tracing::info!(verdict = "mac_app_bundle_ready", measured = true, n_considered = 1, signed = %signed,
                bundle = %bundle_dir(home).display(), "workers run as Amux: macOS shows that name for their permissions");
            eprintln!("amux-server: verdict=mac_app_bundle_ready signed={signed}");
            Some(bundle_exe(home))
        }
        Err(error) => {
            tracing::warn!(verdict = "mac_app_bundle_failed", measured = true, n_considered = 1, %error,
                "workers keep the bare amux-tool-runner, so macOS shows that file name for their permissions");
            eprintln!("amux-server: verdict=mac_app_bundle_failed error={error}");
            None
        }
    }
}

fn info_plist() -> String {
    let usage = "Amux runs your workers. macOS asks here when one needs this.";
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n<dict>\n\
  <key>CFBundleName</key><string>{NAME}</string>\n\
  <key>CFBundleDisplayName</key><string>{NAME}</string>\n\
  <key>CFBundleIdentifier</key><string>{BUNDLE_ID}</string>\n\
  <key>CFBundleExecutable</key><string>{PROGRAM}</string>\n\
  <key>CFBundlePackageType</key><string>APPL</string>\n\
  <key>CFBundleIconFile</key><string>AppIcon</string>\n\
  <key>CFBundleShortVersionString</key><string>{FORMAT}</string>\n\
  <key>CFBundleVersion</key><string>{FORMAT}</string>\n\
  <key>LSUIElement</key><true/>\n\
  <key>LSBackgroundOnly</key><true/>\n\
  <key>NSAppleEventsUsageDescription</key><string>{usage}</string>\n\
  <key>NSCameraUsageDescription</key><string>{usage}</string>\n\
  <key>NSMicrophoneUsageDescription</key><string>{usage}</string>\n\
</dict>\n</plist>\n")
}

/// Run `cmd` to its end, or kill it after `limit`. Ok holds its stdout.
fn run_for(cmd: &mut std::process::Command, limit: Duration) -> Result<String, String> {
    use std::process::Stdio;
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    let t = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if t.elapsed() < limit => std::thread::sleep(Duration::from_millis(25)),
            Ok(None) => {
                note("kill a step that ran too long", child.kill());
                note("reap a step that ran too long", child.wait());
                return Err(format!("did not finish in {} s", limit.as_secs()));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(format!("exit {}: {}", out.status.code().unwrap_or(-1), err.lines().last().unwrap_or("").trim()))
    }
}

/// A step whose failure changes nothing that follows, said once on stderr
/// (launchd keeps it in the server log; tracing is not up during boot).
fn note<T, E: std::fmt::Display>(what: &str, r: Result<T, E>) {
    if let Err(e) = r {
        eprintln!("amux-server: verdict=mac_app_step_failed step={what:?} error={e}");
    }
}

/// The identity the deploy signs with (`scripts/rust-auto-build.sh`), when this
/// Mac has it; else an ad-hoc signature, whose grants a rebuild forgets.
fn identity() -> String {
    let want = std::env::var("AMUX_CODESIGN_IDENTITY").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "amux-dev".into());
    let listed = run_for(std::process::Command::new("/usr/bin/security").args(["find-identity", "-v", "-p", "codesigning"]), Duration::from_secs(10))
        .is_ok_and(|out| out.contains(&format!("\"{want}\"")));
    if listed { want } else { "-".into() }
}

/// Build the bundle beside the old one, sign and verify it, then put it in
/// place. Returns how it was signed.
fn build(home: &Path, runner: &Path) -> Result<String, String> {
    use std::os::fd::AsRawFd;
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).map_err(|e| e.to_string())?;
    // One builder at a time: scratch servers and the fleet server share ~/.amux.
    let lock = std::fs::File::create(bin.join(format!(".{NAME}.app.lock"))).map_err(|e| e.to_string())?;
    // SAFETY: flock on a file this function owns; released when it closes.
    unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) };
    if let Some(signed) = current(home, runner) {
        return Ok(signed);
    }
    let key = source_key(runner).ok_or("the runner cannot be read")?;
    let hold = tempfile::Builder::new().prefix(&format!(".{NAME}.app.build")).tempdir_in(&bin).map_err(|e| e.to_string())?;
    let app = hold.path().join(format!("{NAME}.app"));
    let contents = app.join("Contents");
    std::fs::create_dir_all(contents.join("MacOS")).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(contents.join("Resources")).map_err(|e| e.to_string())?;
    std::fs::write(contents.join("Info.plist"), info_plist()).map_err(|e| e.to_string())?;
    // The owner's Amux icon, so System Settings shows the app they know.
    // Absent on a Mac without the app: the bundle then has the generic icon.
    note("copy the Amux icon", std::fs::copy("/Applications/Amux.app/Contents/Resources/AppIcon.icns", contents.join("Resources").join("AppIcon.icns")));
    // A copy to a new name, so macOS shares the blocks (clonefile).
    let exe = contents.join("MacOS").join(PROGRAM);
    std::fs::copy(runner, &exe).map_err(|e| format!("copy: {e}"))?;
    let signed = identity();
    run_for(std::process::Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", signed.as_str(), "--identifier", BUNDLE_ID, "--timestamp=none"]).arg(&app), Duration::from_secs(60))
        .map_err(|e| format!("codesign: {e}"))?;
    run_for(std::process::Command::new("/usr/bin/codesign").args(["--verify", "--strict"]).arg(&app), Duration::from_secs(60))
        .map_err(|e| format!("codesign --verify: {e}"))?;
    note("clear com.apple.provenance", std::process::Command::new("/usr/bin/xattr").args(["-dr", "com.apple.provenance"]).arg(&app).output());
    put_in_place(home, &app)?;
    // LaunchServices learns the name and icon now, not at the first prompt.
    note("register with LaunchServices", run_for(std::process::Command::new(
        "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister")
        .arg("-f").arg(bundle_dir(home)), Duration::from_secs(20)));
    let signed_as = if signed == "-" { "adhoc".to_string() } else { signed };
    std::fs::write(stamp_path(home), format!("{key} {signed_as}\n")).map_err(|e| e.to_string())?;
    Ok(signed_as)
}

/// The bundle path stays: a running terminal or shell may name it. When only
/// the program changed, the new signed program is renamed over the old one
/// (its Info.plist and seal are byte for byte the same). Otherwise the whole
/// bundle is swapped, which leaves its path missing for a moment.
fn put_in_place(home: &Path, app: &Path) -> Result<(), String> {
    let dest = bundle_dir(home);
    let same = |rel: &str| match (std::fs::read(app.join(rel)), std::fs::read(dest.join(rel))) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    let seal = "Contents/_CodeSignature/CodeResources";
    if dest.is_dir() && same("Contents/Info.plist") && same(seal) && same("Contents/Resources/AppIcon.icns") == app.join("Contents/Resources/AppIcon.icns").exists() {
        let exe = format!("Contents/MacOS/{PROGRAM}");
        std::fs::rename(app.join(&exe), dest.join(&exe)).map_err(|e| format!("rename: {e}"))?;
        return Ok(());
    }
    let old = home.join("bin").join(format!(".{NAME}.app.old.{}", std::process::id()));
    if old.exists() {
        note("remove a left-over old bundle", std::fs::remove_dir_all(&old));
    }
    if dest.exists() {
        std::fs::rename(&dest, &old).map_err(|e| format!("move old: {e}"))?;
    }
    let moved = std::fs::rename(app, &dest).map_err(|e| format!("rename: {e}"));
    if moved.is_err() && old.exists() {
        note("put the old bundle back", std::fs::rename(&old, &dest));
    }
    if old.exists() {
        note("remove the old bundle", std::fs::remove_dir_all(&old));
    }
    moved
}

/// The bundle exists to give workers a name. Opened by hand (a double click in
/// Finder) it would otherwise start a second server.
pub fn refuse_server_in_bundle() -> Option<i32> {
    let exe = std::env::current_exe().ok()?;
    in_bundle(&exe).then(|| {
        eprintln!("{NAME}.app runs amux's workers; it has nothing to show by itself. Open the amux app instead.");
        0
    })
}

// ---------------------------------------------------------------------------
// The permissions, measured and requested from inside the bundle
// ---------------------------------------------------------------------------

/// One permission a worker can need. `target` is the app an Automation
/// permission is for.
pub struct Permission {
    pub id: &'static str,
    pub name: &'static str,
    pub used_for: &'static str,
    /// System Settings > Privacy & Security pane.
    pub pane: &'static str,
    /// macOS has a prompt for it. Full Disk Access has none.
    pub prompts: bool,
    pub target: Option<&'static str>,
}

pub const PERMISSIONS: &[Permission] = &[
    Permission { id: "full_disk", name: "Full Disk Access", pane: "Privacy_AllFiles", prompts: false, target: None,
        used_for: "Reading Messages (chat.db), Mail, Safari and other apps' data." },
    Permission { id: "accessibility", name: "Accessibility", pane: "Privacy_Accessibility", prompts: true, target: None,
        used_for: "Clicking and typing in other apps from a worker's scripts." },
    Permission { id: "screen", name: "Screen Recording", pane: "Privacy_ScreenCapture", prompts: true, target: None,
        used_for: "Screenshots and window captures a worker takes." },
    Permission { id: "messages", name: "Automation: Messages", pane: "Privacy_Automation", prompts: true, target: Some("com.apple.MobileSMS"),
        used_for: "Sending iMessages through Messages." },
    Permission { id: "system_events", name: "Automation: System Events", pane: "Privacy_Automation", prompts: true, target: Some("com.apple.systemevents"),
        used_for: "AppleScript that drives other apps' menus and windows." },
];

pub fn permission(id: &str) -> Option<&'static Permission> {
    PERMISSIONS.iter().find(|p| p.id == id)
}

pub fn pane_url(p: &Permission) -> String {
    format!("x-apple.systempreferences:com.apple.preference.security?{}", p.pane)
}

#[cfg(target_os = "macos")]
mod ffi {
    use std::ffi::c_void;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        pub static kCFBooleanTrue: *const c_void;
        // Only their addresses are passed: CFDictionaryKeyCallBacks (6 words)
        // and CFDictionaryValueCallBacks (5 words).
        pub static kCFTypeDictionaryKeyCallBacks: [usize; 6];
        pub static kCFTypeDictionaryValueCallBacks: [usize; 5];
        pub fn CFDictionaryCreate(alloc: *const c_void, keys: *const *const c_void, values: *const *const c_void, n: isize,
                                  kcb: *const c_void, vcb: *const c_void) -> *const c_void;
        pub fn CFRelease(cf: *const c_void);
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub fn CGPreflightScreenCaptureAccess() -> u8;
        pub fn CGRequestScreenCaptureAccess() -> u8;
    }
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        pub static kAXTrustedCheckOptionPrompt: *const c_void;
        pub fn AXIsProcessTrusted() -> u8;
        pub fn AXIsProcessTrustedWithOptions(options: *const c_void) -> u8;
    }
    /// AEDataModel.h packs its structs to 2 bytes.
    #[repr(C, packed(2))]
    pub struct AEDesc {
        pub descriptor_type: u32,
        pub data_handle: *mut c_void,
    }
    #[link(name = "CoreServices", kind = "framework")]
    extern "C" {
        pub fn AECreateDesc(type_code: u32, data: *const c_void, size: isize, result: *mut AEDesc) -> i16;
        pub fn AEDisposeDesc(desc: *mut AEDesc) -> i16;
        pub fn AEDeterminePermissionToAutomateTarget(target: *const AEDesc, class: u32, id: u32, ask: u8) -> i32;
    }
    pub const TYPE_BUNDLE_ID: u32 = u32::from_be_bytes(*b"bund");
    pub const TYPE_WILDCARD: u32 = u32::from_be_bytes(*b"****");
}

/// (state, why): state is `granted`, `not_granted` or `unknown`.
#[cfg(target_os = "macos")]
fn measure(p: &Permission, ask: bool) -> (&'static str, String) {
    match p.id {
        "full_disk" => full_disk(),
        // SAFETY: argument-free TCC queries that only read this process's grant.
        "accessibility" => if unsafe { ffi::AXIsProcessTrusted() } != 0 { ("granted", "AXIsProcessTrusted".into()) } else { ("not_granted", "AXIsProcessTrusted".into()) },
        "screen" => if unsafe { ffi::CGPreflightScreenCaptureAccess() } != 0 { ("granted", "CGPreflightScreenCaptureAccess".into()) } else { ("not_granted", "CGPreflightScreenCaptureAccess".into()) },
        _ => match p.target {
            Some(bid) => automation(bid, ask),
            None => ("unknown", "no check for this permission".into()),
        },
    }
}

/// macOS has no query for Full Disk Access: read a file only it opens.
#[cfg(target_os = "macos")]
fn full_disk() -> (&'static str, String) {
    let home = std::env::var("HOME").unwrap_or_default();
    let probes = [format!("{home}/Library/Messages/chat.db"), "/Library/Application Support/com.apple.TCC/TCC.db".to_string()];
    for f in &probes {
        match std::fs::File::open(f) {
            Ok(_) => return ("granted", format!("read {f}")),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(libc::EPERM) =>
                return ("not_granted", format!("macOS refused reading {f}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return ("unknown", format!("reading {f}: {e}")),
        }
    }
    ("unknown", "none of the files only Full Disk Access opens exists here".into())
}

#[cfg(target_os = "macos")]
fn automation(bid: &str, ask: bool) -> (&'static str, String) {
    let mut desc = ffi::AEDesc { descriptor_type: 0, data_handle: std::ptr::null_mut() };
    // SAFETY: AECreateDesc copies `bid`'s bytes into a new descriptor, which is
    // disposed below; the descriptor outlives the permission call that reads it.
    let status = unsafe {
        if ffi::AECreateDesc(ffi::TYPE_BUNDLE_ID, bid.as_ptr().cast(), bid.len() as isize, &mut desc) != 0 {
            return ("unknown", "could not describe the target app".into());
        }
        let s = ffi::AEDeterminePermissionToAutomateTarget(&desc, ffi::TYPE_WILDCARD, ffi::TYPE_WILDCARD, ask as u8);
        ffi::AEDisposeDesc(&mut desc);
        s
    };
    match status {
        0 => ("granted", "AEDeterminePermissionToAutomateTarget".into()),
        -1743 => ("not_granted", "macOS has a refusal on record".into()),
        -1744 => ("not_granted", "never asked yet".into()),
        -600 => ("unknown", format!("{bid} is not running, so macOS cannot say")),
        s => ("unknown", format!("AEDeterminePermissionToAutomateTarget returned {s}")),
    }
}

#[cfg(target_os = "macos")]
fn ask(p: &Permission) {
    match p.id {
        // SAFETY: TCC calls that show the system's own prompt for this process.
        "screen" => unsafe { ffi::CGRequestScreenCaptureAccess(); },
        "accessibility" => unsafe {
            let keys = [ffi::kAXTrustedCheckOptionPrompt];
            let values = [ffi::kCFBooleanTrue];
            let d = ffi::CFDictionaryCreate(std::ptr::null(), keys.as_ptr(), values.as_ptr(), 1,
                (&raw const ffi::kCFTypeDictionaryKeyCallBacks).cast(), (&raw const ffi::kCFTypeDictionaryValueCallBacks).cast());
            ffi::AXIsProcessTrustedWithOptions(d);
            if !d.is_null() { ffi::CFRelease(d) }
        },
        _ => if let Some(bid) = p.target {
            // macOS can only ask about an app that is running: start it hidden.
            note("start the target app", std::process::Command::new("/usr/bin/open").args(["-g", "-j", "-b", bid]).status());
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(10) && automation(bid, false).0 == "unknown" {
                std::thread::sleep(Duration::from_millis(250));
            }
            automation(bid, true);
        },
    }
}

/// `mac-permissions check --out FILE` | `request ID` | `probe`.
pub fn main_if_called() -> Option<i32> {
    let mut args = std::env::args().skip(1);
    if args.next()? != "mac-permissions" {
        return None;
    }
    Some(cli(&args.collect::<Vec<_>>()))
}

#[cfg(not(target_os = "macos"))]
fn cli(_: &[String]) -> i32 {
    eprintln!("mac-permissions: only on a Mac");
    2
}

#[cfg(target_os = "macos")]
fn cli(args: &[String]) -> i32 {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("probe") => { println!("ok"); 0 }
        Some("check") => {
            let rows: serde_json::Map<String, serde_json::Value> = PERMISSIONS.iter().map(|p| {
                let (state, why) = measure(p, false);
                (p.id.to_string(), serde_json::json!({"state": state, "why": why}))
            }).collect();
            let out = serde_json::json!({"ok": true, "pid": std::process::id(), "exe": exe, "permissions": rows});
            match args.iter().position(|a| a == "--out").and_then(|i| args.get(i + 1)) {
                Some(f) => match std::fs::write(f, out.to_string()) { Ok(()) => 0, Err(e) => { eprintln!("mac-permissions: {e}"); 1 } },
                None => { println!("{out}"); 0 }
            }
        }
        Some("request") => {
            let Some(p) = args.get(1).and_then(|id| permission(id)) else {
                eprintln!("mac-permissions request: unknown permission");
                return 2;
            };
            ask(p);
            // Stay a while, so the prompt has a process to answer, and end as
            // soon as the owner says yes.
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(120) && measure(p, false).0 != "granted" {
                std::thread::sleep(Duration::from_secs(1));
            }
            0
        }
        _ => { eprintln!("usage: mac-permissions check [--out FILE] | request ID | probe"); 2 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundle_is_named_amux_and_never_shows_in_the_dock() {
        let p = info_plist();
        assert!(p.contains("<key>CFBundleName</key><string>Amux</string>"));
        assert!(p.contains("<key>CFBundleDisplayName</key><string>Amux</string>"));
        assert!(p.contains(&format!("<key>CFBundleExecutable</key><string>{PROGRAM}</string>")));
        assert!(p.contains("<key>LSBackgroundOnly</key><true/>"));
    }

    #[test]
    fn a_program_in_the_bundle_is_recognised_and_keeps_the_runner_name() {
        let home = Path::new("/Users/x/.amux");
        let exe = bundle_exe(home);
        assert!(in_bundle(&exe));
        assert!(!in_bundle(&home.join("bin").join(PROGRAM)));
        // The census tells a runner by its file name (tool_host::is_runner).
        #[cfg(unix)]
        assert!(crate::tool_host::is_runner(&exe.to_string_lossy()));
    }

    #[test]
    fn a_stale_or_missing_stamp_is_not_current() {
        let d = tempfile::tempdir().unwrap();
        let runner = d.path().join("runner");
        std::fs::write(&runner, b"one").unwrap();
        assert_eq!(current(d.path(), &runner), None, "no bundle yet");
        let exe = bundle_exe(d.path());
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"one").unwrap();
        std::fs::write(stamp_path(d.path()), format!("{} amux-dev\n", source_key(&runner).unwrap())).unwrap();
        assert_eq!(current(d.path(), &runner).as_deref(), Some("amux-dev"));
        std::fs::write(&runner, b"a new build").unwrap();
        assert_eq!(current(d.path(), &runner), None, "a new runner makes the bundle stale");
    }

    #[test]
    fn every_permission_names_a_pane_and_only_full_disk_has_no_prompt() {
        for p in PERMISSIONS {
            assert!(pane_url(p).starts_with("x-apple.systempreferences:com.apple.preference.security?Privacy_"));
            assert_eq!(p.prompts, p.id != "full_disk", "{}", p.id);
        }
    }
}
