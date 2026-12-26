//! No way to an artifact but through the decision (docs/design/table-artifacts.md).
//!
//! A store takes an `Allowed`, which only `amux_core::access::authorize` makes,
//! so most ways round it do not compile. This holds the rest: who may call the
//! decision, touch the grants, or open the files behind it.

use std::path::Path;

/// (text, the files under `src/` that may hold it, why).
const ONLY: &[(&str, &[&str], &str)] = &[
    ("access::authorize(", &["api/access.rs"], "one place asks the question; call `access::allow`"),
    ("_amux_artifact_grants", &["api/access.rs", "api/tables.rs", "invariants/checks.rs"], "a grant is written by `access` alone (tables.rs: its tests; checks.rs: the units of its times)"),
    ("_amux_access_tokens", &["api/access.rs", "invariants/checks.rs"], "a token is made and read by `access` alone (checks.rs: the units of its times)"),
    ("stream_store::", &["api/streams.rs"], "`streams` alone opens a stream, once `access::allow` has answered"),
    ("_amux_definition_", &["api/definitions.rs", "api/definitions_tests.rs", "invariants/checks.rs", "runtime_jobs/storage.rs"], "a worker's versions, users and runs are read by `definitions` alone, after it asked (storage.rs: how long they are kept)"),
    ("\"shared-tables\"", &["api/table_store.rs", "api/tables.rs"], "`table_store` alone opens a shared table's file (tables.rs names where it is kept)"),
];

fn found(rel: &str, src: &str) -> Vec<String> {
    ONLY.iter()
        .filter(|(text, may, _)| src.contains(text) && !may.contains(&rel))
        .map(|(text, _, why)| format!("src/{rel} has {text}: {why}"))
        .collect()
}

fn walk(dir: &Path, root: &Path, out: &mut Vec<String>, n: &mut usize) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, root, out, n);
        } else if p.extension().is_some_and(|x| x == "rs") {
            *n += 1;
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            out.extend(found(&rel, &std::fs::read_to_string(&p).unwrap()));
        }
    }
}

#[test]
fn every_way_to_an_artifact_asks_first() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let (mut out, mut n) = (Vec::new(), 0);
    walk(&root, &root, &mut out, &mut n);
    assert!(n > 200, "only {n} files were read");
    assert!(out.is_empty(), "{}", out.join("\n"));
    // Each text is where it is said to be, so a rename does not leave this checking nothing.
    for (text, may, _) in ONLY {
        assert!(std::fs::read_to_string(root.join(may[0])).unwrap().contains(text), "{} no longer has {text}", may[0]);
    }
}

#[test]
fn a_new_way_round_is_named() {
    for (text, _, _) in ONLY {
        assert_eq!(found("api/new.rs", &format!("let x = {text}")).len(), 1, "{text}");
    }
}
