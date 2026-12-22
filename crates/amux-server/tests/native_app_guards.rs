//! Guards on amux's native apps (research/athena-vs-amux-2026-12-20.md items
//! 15 and 19). Both are cheap tree scans in the legacy_port_guard shape.
//!
//! 1. NO OPEN ELECTRON FUSES. Athena ships with RunAsNode and the inspect
//!    flags on and asar integrity off, so any local process can run code with
//!    its Accessibility and Screen Recording grants. amux ships no Electron app
//!    today. If one appears (a package.json depending on `electron`), its
//!    fuses must be set in the repo, with RunAsNode and the Node inspect
//!    arguments off and embedded asar integrity on.
//! 2. NO LOOSE ENTITLEMENTS. The Mac app is signed with no entitlements file.
//!    An entitlements file anywhere in the repo (or a `--entitlements` flag in
//!    the Mac build) must not grant
//!    `com.apple.security.cs.allow-dyld-environment-variables` or
//!    `com.apple.security.cs.disable-library-validation` unless
//!    [`ENTITLEMENT_REASONS`] names the file and says why.
//! 3. THE APPS' OWN CODE WRITES NO CREDENTIAL TO DISK. The Mac app borrows the
//!    page's owner token in memory (`withAPIToken`), and the iOS app keeps the
//!    door cookies in the Keychain (`DoorSession`) and its bearer in memory
//!    (`AmuxClient`). WebKit is outside this check and does write one: the
//!    sign-in cookies (`__Host-amux_owner`, `amux_door`) sit unencrypted in
//!    `~/Library/HTTPStorages/<bundle id>.binarycookies`, in a folder only that
//!    macOS user can open. A line in `desktop/` or `ios/` Swift that
//!    writes a token, secret, password or bearer to UserDefaults or a file
//!    fails this test; such a value belongs in the Keychain.

use std::path::{Path, PathBuf};

/// Entitlement files allowed to carry a loosening key, each with its reason.
/// Empty today: nothing in amux needs either.
const ENTITLEMENT_REASONS: &[(&str, &str)] = &[];

const LOOSE_ENTITLEMENTS: &[&str] = &[
    "com.apple.security.cs.allow-dyld-environment-variables",
    "com.apple.security.cs.disable-library-validation",
];

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || matches!(name.as_str(), "node_modules" | "target" | "Amux.app" | "build" | "DerivedData" | "Pods") {
            continue;
        }
        if p.is_dir() {
            walk(&p, out);
        } else {
            out.push(p);
        }
    }
}

fn files() -> Vec<PathBuf> {
    let mut v = Vec::new();
    walk(&repo(), &mut v);
    v
}

fn rel(p: &Path) -> String {
    p.strip_prefix(repo()).unwrap_or(p).to_string_lossy().into_owned()
}

/// What is wrong with the Electron fuses the repo sets, given every
/// package.json and every file that could set fuses. Empty means fine.
fn electron_findings(manifests: &[(String, String)], fuse_files: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    let uses = manifests.iter().filter(|(_, t)| {
        serde_json::from_str::<serde_json::Value>(t).ok().is_some_and(|v| {
            ["dependencies", "devDependencies", "optionalDependencies"].iter().any(|k| v[k].get("electron").is_some())
        })
    });
    for (path, _) in uses {
        let all: String = fuse_files.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join("\n");
        let compact: String = all.chars().filter(|c| !c.is_whitespace()).collect();
        let set = |fuse: &str, want: bool| {
            compact.contains(&format!("{fuse}:{want}")) || compact.contains(&format!("[FuseV1Options.{fuse}]:{want}"))
        };
        for (fuse, want) in [("RunAsNode", false), ("EnableNodeCliInspectArguments", false), ("EnableEmbeddedAsarIntegrityValidation", true)] {
            if !set(fuse, want) {
                out.push(format!("{path} depends on electron, but no fuses config in the repo sets {fuse} to {want}"));
            }
        }
    }
    for (path, t) in fuse_files {
        let compact: String = t.chars().filter(|c| !c.is_whitespace()).collect();
        for bad in ["RunAsNode]:true", "RunAsNode:true", "EnableNodeCliInspectArguments]:true", "EnableNodeCliInspectArguments:true",
            "EnableEmbeddedAsarIntegrityValidation]:false", "EnableEmbeddedAsarIntegrityValidation:false"] {
            if compact.contains(bad) {
                out.push(format!("{path} sets {bad}"));
            }
        }
    }
    out
}

fn entitlement_findings(files: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for (path, t) in files {
        for key in LOOSE_ENTITLEMENTS {
            if t.contains(key) && !ENTITLEMENT_REASONS.iter().any(|(p, why)| p == path && !why.trim().is_empty()) {
                out.push(format!("{path} grants {key} with no reason in ENTITLEMENT_REASONS"));
            }
        }
    }
    out
}

/// A Swift line that stores a credential in UserDefaults or a plain file.
fn credential_write(line: &str) -> bool {
    let l = line.trim_start();
    if l.starts_with("//") || l.starts_with("///") || l.starts_with('*') {
        return false;
    }
    let lower = l.to_ascii_lowercase();
    let stores = (lower.contains(".set(") && lower.contains("forkey")) || lower.contains(".write(to");
    let secret = ["token", "secret", "password", "bearer", "cookie"].iter().any(|w| lower.contains(w));
    stores && secret
}

#[test]
fn no_electron_app_ships_with_open_fuses() {
    let all = files();
    let read = |p: &PathBuf| (rel(p), std::fs::read_to_string(p).unwrap_or_default());
    let manifests: Vec<_> = all.iter().filter(|p| p.file_name().is_some_and(|n| n == "package.json")).map(read).collect();
    let fuse_files: Vec<_> = all
        .iter()
        .filter(|p| p.extension().is_some_and(|e| matches!(e.to_str(), Some("js" | "cjs" | "mjs" | "ts" | "json"))))
        .filter(|p| !rel(p).starts_with("crates/amux-dashboard/static/") && !rel(p).starts_with("e2e/"))
        .map(read)
        .filter(|(_, t)| t.contains("FuseV1Options") || t.contains("RunAsNode") || t.contains("EnableEmbeddedAsarIntegrityValidation"))
        .collect();
    assert!(!manifests.is_empty(), "the scan found no package.json at all, so it could not have seen an electron one");
    let found = electron_findings(&manifests, &fuse_files);
    assert!(found.is_empty(), "Electron fuses left open (Athena's mistake):\n{}", found.join("\n"));
}

#[test]
fn no_entitlement_loosens_library_loading_without_a_reason() {
    let all = files();
    let ents: Vec<_> = all
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "entitlements"))
        .map(|p| (rel(p), std::fs::read_to_string(p).unwrap_or_default()))
        .collect();
    assert!(!ents.is_empty(), "the scan found no .entitlements file (ios/ has several), so it saw nothing");
    let found = entitlement_findings(&ents);
    assert!(found.is_empty(), "{}", found.join("\n"));
    let build = std::fs::read_to_string(repo().join("desktop/build-desktop.sh")).unwrap();
    assert!(
        !build.contains("--entitlements") || ENTITLEMENT_REASONS.iter().any(|(p, _)| p.starts_with("desktop/")),
        "desktop/build-desktop.sh signs with an entitlements file; list it in ENTITLEMENT_REASONS with its reason"
    );
}

#[test]
fn the_native_apps_keep_no_credential_in_files_or_defaults() {
    let all = files();
    let mut n = 0;
    let mut found = Vec::new();
    for p in all.iter().filter(|p| p.extension().is_some_and(|e| e == "swift")) {
        let r = rel(p);
        if !(r.starts_with("desktop/") || r.starts_with("ios/")) || r.contains("Tests/") || r.starts_with("desktop/test/") {
            continue;
        }
        n += 1;
        for (i, line) in std::fs::read_to_string(p).unwrap_or_default().lines().enumerate() {
            if credential_write(line) {
                found.push(format!("{r}:{}: {}", i + 1, line.trim()));
            }
        }
    }
    assert!(n > 20, "only {n} app Swift files were scanned");
    assert!(found.is_empty(), "a credential written to a file or UserDefaults; keep it in the Keychain:\n{}", found.join("\n"));
}

#[test]
fn the_rules_catch_what_they_name() {
    // An electron app with no fuses, and one that turns RunAsNode on.
    let m = vec![("app/package.json".to_string(), r#"{"devDependencies":{"electron":"30.0.0"}}"#.to_string())];
    assert_eq!(electron_findings(&m, &[]).len(), 3);
    let good = vec![("forge.config.js".to_string(),
        "new FusesPlugin({ [FuseV1Options.RunAsNode]: false, [FuseV1Options.EnableNodeCliInspectArguments]: false, [FuseV1Options.EnableEmbeddedAsarIntegrityValidation]: true })".to_string())];
    assert!(electron_findings(&m, &good).is_empty());
    let bad = vec![("forge.config.js".to_string(), good[0].1.replace("RunAsNode]: false", "RunAsNode]: true"))];
    assert!(!electron_findings(&m, &bad).is_empty());
    // An entitlement with and without a listed reason.
    let e = vec![("desktop/Amux.entitlements".to_string(), "<key>com.apple.security.cs.disable-library-validation</key><true/>".to_string())];
    assert_eq!(entitlement_findings(&e).len(), 1);
    // A credential write, and the lines that only look like one.
    assert!(credential_write(r#"UserDefaults.standard.set(token, forKey: "apiToken")"#));
    assert!(credential_write(r#"try tokenData.write(to: url, options: .atomic)"#));
    assert!(!credential_write(r#"// the token never goes to UserDefaults.set(x, forKey:)"#));
    assert!(!credential_write(r#"defaults.set(url, forKey: serverURLKey)"#));
}
