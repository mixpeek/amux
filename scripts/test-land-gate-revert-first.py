#!/usr/bin/env python3
"""A missing `Revert:` trailer stops the land gate before its slow legs
(AF-1537). AF-1521's sixth attempt on 12-01 ran 1145 s of Rust, e2e and review
and then read `blocked_by: revert`, a verdict no test could change. Loads the
shipped land_gate.py; checks the decision and that gate() acts on it."""
import inspect
import os
import sys

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(HERE, "scripts"))
import land_gate as g  # noqa: E402

fails = 0


def check(cond, label):
    global fails
    print(("ok   " if cond else "FAIL ") + label)
    fails += 0 if cond else 1


skip = g.revert_blocks_first({"revert": {"verdict": "revert_missing", "missing": ["abc"]}})
check(bool(skip) and "Revert:" in skip, "a missing trailer is a reason to skip the slow legs: %r" % skip)
check(g.revert_blocks_first({"revert": {"verdict": "revert_ok"}}) is None, "a present trailer skips nothing")
check(g.revert_blocks_first({"revert": {"verdict": "revert_ok"}, "owner": {"verdict": "owner_pending"}}) is None,
      "a pending owner approval still runs the tests")
check(g.revert_blocks_first({}) is None, "no revert leg skips nothing")

src = inspect.getsource(g.gate)
check("revert_blocks_first(legs)" in src, "gate() asks before the slow legs")
i, j = src.find("revert_blocks_first(legs)"), src.find("rust_verdict(")
check(0 <= i < j, "the question comes before the Rust leg")
check('"load_skipped"' in src and "a.no_rust = a.no_e2e = a.no_review = skip" in src,
      "gate() skips load, Rust, e2e and review on that reason")
check("verdict=land_gate_revert_first" in src, "the skip is logged with its verdict")

print("land gate revert first: %d failed" % fails)
sys.exit(1 if fails else 0)
