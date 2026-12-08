//! Folders macOS guards with a privacy prompt, and the mounts a walk must not cross.
//!
//! macOS (TCC) asks the owner before any process lists Desktop, Documents,
//! Downloads, the media libraries, iCloud and other apps' data. Every worker,
//! shell and test server amux starts is attributed to the server binary, so a
//! read of one of these folders shows as "amux-server-rs would like to access
//! files in your Documents folder". The binary is ad-hoc signed and every deploy
//! gives it a new code hash, so macOS forgets each answer at the next build and
//! asks again.
//!
//! Measured 2026-12-05: 14 prompts in a day from three readers. The directory
//! name search behind the new-worker folder field listed ~/Documents,
//! ~/Downloads, ~/Desktop, the Google Drive link and the ~/OrbStack NFS mount on
//! every keystroke. The disk-reclaim walk listed ~/Movies/TV and an app
//! container, and its stall watchdog read the unanswered prompt as a hung
//! directory ("quiet_s=60, stepped over").
//!
//! Walks that the owner did not aim at one of these folders step over them.
//! A path the owner names explicitly (a typed `~/Documents/`, a scan root)
//! is still read: then the prompt is the question the owner expects.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Home-relative folders whose contents macOS guards with a prompt.
///
/// Files and Folders (Desktop, Documents, Downloads), media libraries
/// (Music, Pictures, Movies hold the Music, Photos and TV libraries), file
/// providers (iCloud Drive, CloudStorage), other apps' data (Containers,
/// Group Containers) and the per-app stores TCC protects (Mail, Messages,
/// Safari, Calendars, Reminders, Contacts, call history, HomeKit).
pub(crate) const GUARDED_HOME_DIRS: &[&str] = &[
    "Desktop",
    "Documents",
    "Downloads",
    "Music",
    "Pictures",
    "Movies",
    "Library/Mobile Documents",
    "Library/CloudStorage",
    "Library/Containers",
    "Library/Group Containers",
    "Library/Mail",
    "Library/Messages",
    "Library/Safari",
    "Library/Calendars",
    "Library/Reminders",
    "Library/HomeKit",
    "Library/Application Support/AddressBook",
    "Library/Application Support/CallHistoryDB",
    "Library/Application Support/com.apple.TCC",
    // Apple's own app and system data under ~/Library. Measured 2026-12-06:
    // the disk-reclaim walk read ~/Library/Caches/com.apple.Music ("would
    // like to access Apple Music") and stalled 60 s on ~/Library/Photos, and
    // macOS refused it these others. None is space amux may reclaim.
    "Library/Photos",
    "Library/Biome",
    "Library/Cookies",
    "Library/Suggestions",
    "Library/PersonalizationPortrait",
    "Library/Shortcuts",
    "Library/StatusKit",
    "Library/Weather",
    "Library/DoNotDisturb",
    "Library/CoreFollowUp",
    "Library/ContainerManager",
    "Library/Daemon Containers",
    "Library/Metadata",
    "Library/Accounts",
    "Library/IdentityServices",
    "Library/Sharing",
    "Library/Assistant",
    "Library/Trial",
    "Library/Caches/CloudKit",
    "Library/Caches/FamilyCircle",
    "Library/Caches/familycircled",
    "Library/Application Support/Knowledge",
    "Library/Application Support/FileProvider",
    "Library/Application Support/MobileSync",
    ".Trash",
];

/// The guarded folder `path` is in or under, if any. Compared per component
/// and case-insensitively, because the default macOS volume is. Besides the
/// named folders, any `com.apple.*` folder under ~/Library is Apple's own data
/// (`Caches/com.apple.Music` is the Apple Music prompt), so it is guarded too.
pub(crate) fn guarded_root(path: &Path, home: &Path) -> Option<PathBuf> {
    let rel = path.strip_prefix(home).ok()?;
    let rel: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    let named = GUARDED_HOME_DIRS.iter().find_map(|g| {
        let parts: Vec<String> = g.split('/').map(str::to_lowercase).collect();
        (rel.len() >= parts.len() && rel[..parts.len()] == parts[..]).then(|| home.join(g))
    });
    named.or_else(|| {
        if rel.first().map(String::as_str) != Some("library") {
            return None;
        }
        let i = rel.iter().position(|c| c.starts_with("com.apple."))?;
        let mut root = home.to_path_buf();
        // Keep the on-disk spelling of each component, not the lowercased one.
        root.extend(path.strip_prefix(home).ok()?.components().take(i + 1));
        Some(root)
    })
}

/// Every mount point but `/`, read from the kernel's table with `MNT_NOWAIT`
/// so no network filesystem is contacted. A walk checks a path against this
/// BEFORE any stat: a stat of an NFS or SMB mount point is itself a read of a
/// network volume, which macOS also asks about.
#[cfg(target_os = "macos")]
pub(crate) fn mount_points() -> HashSet<PathBuf> {
    let mut out = HashSet::new();
    // SAFETY: getfsstat writes at most `bufsize` bytes into `buf` and returns
    // how many entries it filled; the vec is sized for that before set_len.
    unsafe {
        let n = libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT);
        if n <= 0 {
            return out;
        }
        let cap = n as usize + 8; // mounts can appear between the two calls
        let mut buf: Vec<libc::statfs> = Vec::with_capacity(cap);
        let bytes = (cap * std::mem::size_of::<libc::statfs>()) as libc::c_int;
        let got = libc::getfsstat(buf.as_mut_ptr(), bytes, libc::MNT_NOWAIT);
        if got <= 0 {
            return out;
        }
        buf.set_len(got as usize);
        for s in &buf {
            let p = std::ffi::CStr::from_ptr(s.f_mntonname.as_ptr());
            let p = PathBuf::from(p.to_string_lossy().into_owned());
            if p != Path::new("/") {
                out.insert(p);
            }
        }
    }
    out
}

/// Off macOS there is no privacy prompt to avoid; walks keep their own
/// same-device checks.
#[cfg(not(target_os = "macos"))]
pub(crate) fn mount_points() -> HashSet<PathBuf> {
    HashSet::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guarded_folders_and_everything_under_them_are_named() {
        let home = Path::new("/Users/someone");
        for (p, root) in [
            ("/Users/someone/Documents", "/Users/someone/Documents"),
            ("/Users/someone/Downloads/x/y", "/Users/someone/Downloads"),
            ("/Users/someone/desktop/repo", "/Users/someone/Desktop"),
            ("/Users/someone/Movies/TV", "/Users/someone/Movies"),
            (
                "/Users/someone/Library/Containers/com.apple.MobileSMS/Data",
                "/Users/someone/Library/Containers",
            ),
            (
                "/Users/someone/Library/CloudStorage/GoogleDrive-x",
                "/Users/someone/Library/CloudStorage",
            ),
            ("/Users/someone/Library/Photos/Libraries", "/Users/someone/Library/Photos"),
            ("/Users/someone/Library/Suggestions", "/Users/someone/Library/Suggestions"),
            ("/Users/someone/.Trash/old", "/Users/someone/.Trash"),
            (
                "/Users/someone/Library/Caches/com.apple.Music/x",
                "/Users/someone/Library/Caches/com.apple.Music",
            ),
            (
                "/Users/someone/Library/Application Support/com.apple.sharedfilelist",
                "/Users/someone/Library/Application Support/com.apple.sharedfilelist",
            ),
        ] {
            assert_eq!(guarded_root(Path::new(p), home), Some(PathBuf::from(root)), "{p}");
        }
    }

    #[test]
    fn ordinary_folders_and_paths_outside_home_are_not_guarded() {
        let home = Path::new("/Users/someone");
        for p in [
            "/Users/someone",
            "/Users/someone/Dev/amux",
            "/Users/someone/DocumentsArchive",
            "/Users/someone/Library",
            "/Users/someone/Library/Caches",
            "/Users/someone/Library/Caches/Google",
            "/Users/someone/Library/Developer/Xcode/DerivedData",
            "/Users/someone/Library/Application Support/Code",
            "/Users/someone/Dev/com.apple.sample",
            "/private/tmp/Documents",
        ] {
            assert_eq!(guarded_root(Path::new(p), home), None, "{p}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_mount_table_lists_the_data_volume_and_not_root() {
        let m = mount_points();
        assert!(!m.contains(Path::new("/")), "/ is where every walk starts, not a crossing");
        assert!(
            m.contains(Path::new("/System/Volumes/Data")),
            "a mount table read that found nothing must not pass: {m:?}"
        );
    }
}
