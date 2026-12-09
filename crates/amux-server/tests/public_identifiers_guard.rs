//! Real Mixpeek infrastructure identifiers must not be committed (2026-12-09).
//!
//! This repository is PUBLIC. On 2026-12-09 an SSRF probe against Mixpeek used
//! an in-cluster service hostname for an ephemeral tenant namespace, and that
//! exact name was sitting in this repo's boundary examples and tests. Every
//! identifier here was an honest example when it was typed: an incident
//! namespace, a GCP project in a test fixture, a customer org id pinned in a
//! test. Nothing was watching, so each one stayed.
//!
//! Same shape as `legacy_port_guard.rs`: enumerate the tracked files, fail on
//! the pattern, and keep an allowlist where every row states a REASON, checked
//! in both directions so a row cannot outlive the text it excuses.
//!
//! # What counts as a violation
//!
//! 1. An ephemeral tenant namespace: `ephemeral-r` followed by a digit. Use a
//!    placeholder that is not that shape (`ephemeral-rxxxxxxxx`,
//!    `tenant-ns-example`).
//! 2. Any Kubernetes in-cluster hostname, `<name>.svc.cluster.local`. In docs
//!    use the short service name (`https://amux.default:8824`).
//! 3. Mixpeek's GCP project id. Use `example-project`.
//! 4. A resource id: `org_`, `col_`, `bkt_` or `ns_` followed by 12 or more hex
//!    characters. The all-zero form (`org_0000000000000000`) is the placeholder
//!    and is not a violation.
//!
//! The values themselves belong in local, untracked config (`~/.amux/server.env`,
//! `~/.amux/cloud-test-orgs.json`), never in the tree.

use std::path::{Path, PathBuf};
use std::process::Command;

use regex::Regex;

/// Files permitted to contain a pattern, each with the reason. Keep it short:
/// a row here is a file a published identifier can hide in.
const ALLOW: &[(&str, &str)] = &[
    (
        "crates/amux-server/tests/public_identifiers_guard.rs",
        "this guard: it must contain the patterns it searches for, and its detector tests \
         feed it synthetic hits",
    ),
    // -- owner-tier files whose scrub waits on the owner's approval --
    //
    // boundaries.toml and scripts/hooks/boundary-guard.py are [owner] tier in
    // scripts/review-tiers.txt: their exact diff needs the owner's approval
    // before it lands. The scrub of both is written and held for that approval.
    // When it lands it deletes these two rows, and the mirror check below
    // fails until it does, so the exemption cannot outlive the text.
    (
        "boundaries.toml",
        "owner-tier: tenant-workload-gate block/allow examples name the 2026-10-27 incident \
         namespace; the scrub is held for the owner's approval of its exact diff",
    ),
    (
        "scripts/hooks/boundary-guard.py",
        "owner-tier: one comment names the 2026-10-27 incident namespace; the scrub is held \
         for the owner's approval of its exact diff",
    ),
];

struct Detector {
    rules: Vec<(&'static str, Regex)>,
    resource_id: Regex,
}

impl Detector {
    fn new() -> Self {
        let rules = vec![
            ("ephemeral tenant namespace", Regex::new(r"ephemeral-r[0-9]").unwrap()),
            (
                "in-cluster hostname",
                Regex::new(r"(?i)[a-z0-9-]+\.svc\.cluster\.local").unwrap(),
            ),
            ("Mixpeek GCP project id", Regex::new(r"mixpeek-inference-463103").unwrap()),
        ];
        // \b before the prefix: `org_` must start a token. `x_org_...` is a
        // different identifier and not one of the four resource kinds.
        let resource_id = Regex::new(r"\b(?:org|col|bkt|ns)_([0-9a-f]{12,})").unwrap();
        Detector { rules, resource_id }
    }

    /// Every hit in `text`: (byte offset, rule name).
    fn hits(&self, text: &str) -> Vec<(usize, &'static str)> {
        let mut out = Vec::new();
        for (name, re) in &self.rules {
            for m in re.find_iter(text) {
                out.push((m.start(), *name));
            }
        }
        for c in self.resource_id.captures_iter(text) {
            let hex = c.get(1).unwrap().as_str();
            if hex.bytes().all(|b| b == b'0') {
                continue; // the documented placeholder
            }
            out.push((c.get(0).unwrap().start(), "resource id (org_/col_/bkt_/ns_ + hex)"));
        }
        out.sort();
        out
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

/// The tracked files. Untracked scratch is not published, so it is not policed.
fn tracked_files(root: &Path) -> Vec<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .expect("run git ls-files: this guard enumerates TRACKED files and needs git");
    assert!(
        out.status.success(),
        "git ls-files failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

#[test]
fn no_mixpeek_infrastructure_identifiers_in_tracked_files() {
    let root = workspace_root();
    let det = Detector::new();
    let files = tracked_files(&root);
    let mut read = 0usize;
    let mut violations = Vec::new();
    for rel in &files {
        if ALLOW.iter().any(|(a, _)| *a == rel) {
            continue;
        }
        // Not valid UTF-8 (images, fonts, archives) or deleted in the worktree.
        let Ok(text) = std::fs::read_to_string(root.join(rel)) else {
            continue;
        };
        read += 1;
        for (at, rule) in det.hits(&text) {
            let line_no = text[..at].matches('\n').count() + 1;
            let line = text.lines().nth(line_no - 1).unwrap_or("").trim();
            let line: String = line.chars().take(160).collect();
            violations.push(format!("  {rel}:{line_no}  [{rule}]  {line}"));
        }
    }
    assert!(
        read > 1000,
        "read only {read} of {} tracked files as text: the scan is broken, not the tree clean",
        files.len()
    );
    assert!(
        violations.is_empty(),
        "\nReal Mixpeek infrastructure identifier(s) in {} place(s) of this PUBLIC repo:\n{}\n\n\
         Replace each with a placeholder that does not match:\n\
           * namespace ........ ephemeral-rxxxxxxxx or tenant-ns-example\n\
           * in-cluster host .. the short service name (https://amux.default:8824)\n\
           * GCP project ...... example-project\n\
           * resource id ...... org_0000000000000000\n\
         Real values go in local config (~/.amux/server.env, ~/.amux/cloud-test-orgs.json).\n\
         If a literal is genuinely required, add it to ALLOW in this file WITH THE REASON.\n",
        violations.len(),
        violations.join("\n")
    );
}

/// An allowlist row must still be needed and must say why. A stale row is a
/// file quietly outside the guard.
#[test]
fn allowlist_rows_are_live_and_reasoned() {
    let root = workspace_root();
    let det = Detector::new();
    let tracked = tracked_files(&root);
    for (path, reason) in ALLOW {
        assert!(reason.len() > 20, "ALLOW row {path} has no real reason");
        assert!(
            tracked.iter().any(|t| t == path),
            "ALLOW row {path} is not a tracked file: delete the row"
        );
        let text = std::fs::read_to_string(root.join(path)).expect("read allowlisted file");
        assert!(
            !det.hits(&text).is_empty(),
            "{path} is allowlisted but no longer contains an identifier: delete the row so \
             the file is guarded again"
        );
    }
}

/// Ethos rule 7: a walk over a clean tree passes whether or not the detector
/// works. Drive it directly, on both sides of each line it draws. The hits are
/// synthetic, never real values.
#[test]
fn the_detector_can_actually_fail() {
    let det = Detector::new();
    let hit = |s: &str| !det.hits(s).is_empty();
    // 1. namespace
    assert!(hit("kubectl -n ephemeral-r123 get pods"));
    assert!(!hit("kubectl -n ephemeral-rxxxxxxxx get pods"));
    assert!(!hit("kubectl -n tenant-ns-example get pods"));
    // 2. in-cluster hostname
    assert!(hit("http://api.some-ns.svc.cluster.local/v1"));
    assert!(hit("https://AMUX.DEFAULT.SVC.CLUSTER.LOCAL:8824"));
    assert!(!hit("https://amux.default:8824"));
    assert!(!hit(r"'[\w-]+\.svc(?:\.cluster\.local)?\b'"));
    // 3. project id
    assert!(hit("gcloud --project mixpeek-inference-463103 x"));
    assert!(!hit("gcloud --project example-project x"));
    // 4. resource ids
    for p in ["org_", "col_", "bkt_", "ns_"] {
        assert!(hit(&format!("{p}0123456789abcdef")), "{p} with hex");
        assert!(!hit(&format!("{p}0000000000000000")), "{p} placeholder");
    }
    assert!(!hit("org_0123456789a"), "11 hex chars is short of the line");
    assert!(!hit("gs://bucket/ns_9"));
    assert!(!hit("my_org_0123456789abcdef"), "prefix must start a token");
    // The report names the line.
    let text = "a\nb\nurl: http://x.y.svc.cluster.local\n";
    let (at, _) = det.hits(text)[0];
    assert_eq!(text[..at].matches('\n').count() + 1, 3);
}
