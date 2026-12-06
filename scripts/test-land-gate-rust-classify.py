#!/usr/bin/env python3
"""The land gate's Rust leg says when a rerun could not classify a failure
(AF-1629). On 12-06 AF-1617's land read rust_fail on dead_pane_status with
flaky=[] and inherited=[] although the test fails on origin/main too: a rerun
that returns no result counted as "still failing, and not on main". Stubs
nextest and checks the classification, the report lines and the log verdict."""
import os
import sys
import tempfile

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(HERE, "scripts"))
import land_gate as g  # noqa: E402

fails = 0


def check(cond, label):
    global fails
    print(("ok   " if cond else "FAIL ") + label)
    fails += 0 if cond else 1


T = "amux-server::dead_pane_status retained"
g.rust_filter = lambda files, pkgs, tree: ("expr", [])
g.crate_pkgs = lambda tree: {}
g.LOG = os.path.join(tempfile.mkdtemp(), "land.log")


def run(candidate_rerun, base_run):
    calls = []

    def nextest(tree, expr, extra=(), timeout=0):
        calls.append(tree)
        if len(calls) == 1:
            return [T], "Summary 1 failed", 1.0
        return (candidate_rerun if tree == "cand" else base_run), "rerun exited 101 with no FAIL line", 1.0
    g.nextest = nextest
    return g.rust_leg(".", "cand", ["crates/amux-server/src/x.rs"], lambda: "base")


v = run(None, None)
check(v["verdict"] == "rust_fail" and v["failing"] == [T], "an unmeasured rerun still blocks: it cannot claim a pass")
check("rerun_unmeasured" in v and "base_unmeasured" in v, "both unmeasured reruns are recorded")
text = g.render({"owner": {"verdict": "owner_not_needed"}, "revert": {"verdict": "revert_ok"},
                 "rust": v, "e2e": {"verdict": "e2e_pass"}, "review": {"verdict": "review_pass"}})
check("could be judged flaky" in text and "could be judged inherited" in text, "the report names both gaps")
check("verdict=rust_failures_unclassified failing=1 rerun_measured=False base_measured=False" in open(g.LOG).read(),
      "the gap is logged with its verdict")

v = run([T], [T])
check(v["verdict"] == "rust_pass" and v["inherited"] == [T], "a failure that also fails on main is inherited")
check("rerun_unmeasured" not in v and "base_unmeasured" not in v, "measured reruns record no gap")

v = run([], None)
check(v["verdict"] == "rust_pass" and v["flaky"] == [T], "a failure that passes on rerun is flaky")

v = run([T], [])
check(v["verdict"] == "rust_fail" and "base_unmeasured" not in v, "a failure only on the change blocks, with no gap")

print("land gate rust classify: %d failed" % fails)
sys.exit(1 if fails else 0)
