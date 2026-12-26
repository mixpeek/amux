//! docs/design/reviews.md: a review is a record, and a required one is a setting nobody has turned on.
//! scripts/ci-affected.mjs (TREE_GUARDS) runs this when one of these files gains a line about reviews.

/// Nothing that lets a change land, deploy or send reads this record.
#[test]
fn no_gate_reads_reviews() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for f in ["scripts/land_gate.py", "scripts/git-hooks/pre-push", "scripts/rust-auto-build.sh", "crates/amux-server/src/api/land_approvals.rs", "crates/amux-server/src/api/land_queue.rs", "crates/amux-server/src/api/standing_approvals.rs"] {
        let text = std::fs::read_to_string(root.join(f)).unwrap_or_else(|e| panic!("{f}: {e}"));
        assert!(!text.contains("/api/reviews") && !text.contains("reviews::"), "{f} reads the review record; docs/design/reviews.md says a required review is a setting nobody has turned on");
    }
}
