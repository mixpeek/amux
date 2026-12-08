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
LOGP = os.path.join(tempfile.mkdtemp(), "land.log")
g.LOG = LOGP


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
check("verdict=rust_failures_unclassified failing=1 rerun_measured=False base_measured=False" in open(LOGP).read(),
      "the gap is logged with its verdict")

v = run([T], [T])
check(v["verdict"] == "rust_pass" and v["inherited"] == [T], "a failure that also fails on main is inherited")
check("rerun_unmeasured" not in v and "base_unmeasured" not in v, "measured reruns record no gap")

v = run([], None)
check(v["verdict"] == "rust_pass" and v["flaky"] == [T], "a failure that passes on rerun is flaky")

v = run([T], [])
check(v["verdict"] == "rust_fail" and "base_unmeasured" not in v, "a failure only on the change blocks, with no gap")

# AF-1620: a run stopped by the cargo memory cap is retried once at half the
# parallelism, logged, and judged on the retry.
import types  # noqa: E402
stop = '{"event": "cargo_budget_stopped", "reason": "memory", "peak_rss_bytes": 26814283776}'
ok = "        PASS [   1.0s] amux-server x\n     Summary [   1.0s] 1 test run: 1 passed\n"
seen = []


def fake_sh(cmd, cwd=None, env=None, timeout=600, check=False):
    seen.append(dict(env))
    out = stop if len(seen) == 1 else ok
    return types.SimpleNamespace(returncode=101 if len(seen) == 1 else 0, stdout=out, stderr="")


import importlib  # noqa: E402
g2 = importlib.reload(g)
g2.LOG = LOGP  # reload reset LOG to the real ~/.amux/logs/land-gate.log
g2.sh = fake_sh
os.environ.update(CARGO_BUILD_JOBS="12", NEXTEST_TEST_THREADS="8")
f, detail, _ = g2.nextest("tree", "expr")
check(len(seen) == 2, "a memory stop is retried once (%d runs)" % len(seen))
check(seen[-1].get("CARGO_BUILD_JOBS") == "6" and seen[-1].get("NEXTEST_TEST_THREADS") == "4",
      "the retry halves build jobs and test threads")
check(f == [] and "Summary" in detail, "the retry's result is the verdict")
check("verdict=rust_memory_stop_retry_halved build_jobs=6 test_threads=4" in open(LOGP).read(),
      "the retry is logged with its verdict")
seen.clear()
g2.sh = lambda *a, **k: (seen.append(1), types.SimpleNamespace(returncode=101, stdout=stop, stderr=""))[1]
f, detail, _ = g2.nextest("tree", "expr")
check(len(seen) == 2 and f is None, "a second memory stop is unmeasured, not retried again")

print("land gate rust classify: %d failed" % fails)
sys.exit(1 if fails else 0)
