//! Customer and prospect names must not land in this public repo (owner, 2026-12-19).
//!
//! On 2026-12-19 about 200 files on main named customers: their workspace
//! plans with contacts' names and emails, their hostnames, and lane names in
//! tests and docs. Each was added by a lane that had a reason, and nothing was
//! watching. Customer material lives outside the repo (`~/.amux/cloud-plans/`
//! for workspace plans) and examples use made-up companies (Contoso, Fabrikam,
//! Acme Property and so on).
//!
//! The list below holds FNV-1a hashes of the lowercased names, so this file
//! does not itself publish them. Every word in a tracked text file is checked,
//! and so is every pair of neighbouring words joined together ("blue yonder",
//! "fourth-coffee"). Add a customer by adding its hash:
//!
//!     python3 -c "import sys;h=0xcbf29ce484222325;[h:=((h^b)*0x100000001b3)&(2**64-1) for b in sys.argv[1].encode()];print(hex(h))" name
//!
//! On failure it names the file, the line and the word, so the fix is one rename.

use std::path::Path;
use std::process::Command;

const NAMES: &[u64] = &[
    0x07c6_41e2_ad58_2324,
    0x16b7_2425_2aca_1ab9,
    0x1843_1ae6_3a11_a100,
    0x2160_c54c_9048_c630,
    0x2e4e_aacc_7428_ffa8,
    0x3f55_e89c_e1ff_fcab,
    0x42dd_ec2a_93c8_acc5,
    0x53e9_a760_3ab6_817b,
    0x5594_16e9_c3ad_ef7f,
    0x804f_e21a_c6fb_e955,
    0x830e_16b9_1246_38ee,
    0x8a7f_7d57_3f80_c301,
    0x9b5d_722e_279c_30a3,
    0xa38c_3e7c_e9fd_d547,
    0xa98f_42f5_c5ef_f2a0,
    0xb65c_5eb9_dbbc_b64f,
    0xbb5b_37f5_06f4_b104,
    0xbc8c_f803_ad25_53ed,
    0xd7a3_0ddb_f362_72ff,
    0xe3a5_c7ef_84d0_0cef,
    0xe4fa_0d23_ed9f_0866,
    0xeb1b_e8c6_606d_6255,
    0xedf0_102b_2730_3312,
];

/// Paths that may still name one, each with its reason. Shrink this; never grow it without a reason.
const ALLOW: &[(&str, &str)] = &[
    ("boundaries.toml", "owner-gated: names a live lane and a browser profile; the owner renames them"),
    ("crates/amux-server/migrations/", "applied migrations are append-only; their comments stay as written"),
    ("crates/amux-server/src/api/vault.rs", "owner-gated ([owner] in review-tiers.txt): one comment, for the owner to rename"),
    ("crates/amux-server/src/api/vault_secrets.rs", "owner-gated ([owner] in review-tiers.txt): a test lane name, for the owner to rename"),
    (".github/workflows/cloud-exec-check.yml", "reads a live container path; renaming it needs the container moved first"),
    ("crates/amux-dashboard/static/vendor/", "third-party bundle"),
    ("frustrations.md", "an entry's SESSION names the live lane that filed it, and AF-780 keeps it as written until that lane signs off"),
];

const FNV_START: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

fn fnv(s: &str) -> u64 {
    s.bytes().fold(FNV_START, |h, b| (h ^ u64::from(b)).wrapping_mul(FNV_PRIME))
}

/// Each byte of a word in lower case, and 0 for a byte that ends one.
const WORD: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut b = 0usize;
    while b < 256 {
        if (b as u8).is_ascii_alphanumeric() {
            t[b] = (b as u8).to_ascii_lowercase();
        }
        b += 1;
    }
    t
};

/// The words of `text` that are a listed name, alone or joined with the next word.
fn named(text: &str) -> Vec<String> {
    named_in(text, NAMES)
}

/// One pass that hashes as it reads. FNV-1a of two words joined is the first
/// word's hash carried on through the second, so a pair needs no string either.
/// The loop calls no function per byte: tests are built without optimisation,
/// where each call costs more than the work.
fn named_in(text: &str, names: &[u64]) -> Vec<String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    // The word before this one: where it starts and ends, and its hash.
    let (mut from, mut to, mut before) = (0, 0, FNV_START);
    let mut i = 0;
    while i < b.len() {
        if WORD[b[i] as usize] == 0 {
            i += 1;
            continue;
        }
        let start = i;
        let (mut word, mut pair) = (FNV_START, before);
        while i < b.len() {
            let c = WORD[b[i] as usize];
            if c == 0 {
                break;
            }
            word = (word ^ c as u64).wrapping_mul(FNV_PRIME);
            pair = (pair ^ c as u64).wrapping_mul(FNV_PRIME);
            i += 1;
        }
        // Both halves of a pair are real words, so "wts" and "o" do not join into a name.
        if to - from >= 3 && i - start >= 3 && names.contains(&pair) {
            out.push(format!("{}{}", &text[from..to], &text[start..i]).to_ascii_lowercase());
        }
        if names.contains(&word) {
            out.push(text[start..i].to_ascii_lowercase());
        }
        (from, to, before) = (start, i, word);
    }
    out
}

#[test]
fn the_name_check_can_fail() {
    // A made-up name is not flagged, and the hash really is FNV-1a 64 (its published test vector).
    assert_eq!(fnv("a"), 0xaf63_dc4c_8601_ec8c);
    let text = "Contoso and Fabrikam, at acme-property.amux.io; wts o";
    assert!(named(text).is_empty());
    // With those made-up names listed, each is found: alone, in any case, and
    // as two words joined. A short half never joins.
    let listed = [fnv("contoso"), fnv("fabrikam"), fnv("acmeproperty"), fnv("atacme")];
    assert_eq!(named_in(text, &listed), ["contoso", "fabrikam", "acmeproperty"]);
    assert_eq!(named_in("Acme\u{2014}PROPERTY", &listed), ["acmeproperty"]);
    assert!(named_in("contosos acme the property, at acme", &listed).is_empty());
}

#[test]
fn no_customer_names_in_tracked_files() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = Command::new("git").arg("-C").arg(&root).args(["ls-files", "-z"]).output().expect("git ls-files");
    assert!(out.status.success(), "git ls-files failed");
    let (mut scanned, mut hits) = (0usize, Vec::new());
    for rel in out.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        let rel = String::from_utf8_lossy(rel).into_owned();
        for w in named(&rel) {
            hits.push(format!("{rel}: the file name ({w})"));
        }
        if ALLOW.iter().any(|(p, _)| rel.starts_with(p)) {
            continue;
        }
        let Ok(bytes) = std::fs::read(root.join(&rel)) else { continue };
        if bytes.len() > 4 << 20 || bytes.iter().take(8000).any(|b| *b == 0) {
            continue;
        }
        scanned += 1;
        for (n, line) in String::from_utf8_lossy(&bytes).lines().enumerate() {
            for w in named(line) {
                hits.push(format!("{rel}:{}: {w}", n + 1));
            }
        }
    }
    assert!(scanned > 1000, "scanned only {scanned} files: the walk did not cover the repo");
    assert!(
        hits.is_empty(),
        "{} customer name(s) in the public repo. Use a made-up company, or keep the material outside the repo:\n{}",
        hits.len(),
        hits.join("\n")
    );
}
