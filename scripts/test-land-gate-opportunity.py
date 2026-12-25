#!/usr/bin/env python3
"""A worker started to cut CI/CD time cannot land a change that skips a test (MSG-166909), and
nobody else's land is held to that rule. Runs the shipped land_gate.opportunity_leg on a real
repository."""
import json
import os
import subprocess
import sys
import tempfile

home = tempfile.mkdtemp(prefix="opp-gate-")
os.environ["HOME"] = home
os.environ["AMUX_HOME"] = os.path.join(home, ".amux")
for k in ("AMUX_SESSION", "AMUX_WORKER", "AMUX_ISOLATED_WORKER"):
    os.environ.pop(k, None)
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import land_gate as g  # noqa: E402

fails = 0


def check(cond, label):
    global fails
    print(("ok   " if cond else "FAIL ") + label)
    fails += 0 if cond else 1


repo = os.path.join(home, "repo")
os.makedirs(os.path.join(repo, "e2e"))


def run(*a):
    return subprocess.run(["git", "-C", repo, "-c", "user.name=t", "-c", "user.email=t@t.invalid", "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false"] + list(a),
                          check=True, capture_output=True, text=True).stdout.strip()


def commit(text, msg):
    with open(os.path.join(repo, "e2e", "a.spec.ts"), "w") as f:
        f.write(text)
    run("add", "-A")
    run("commit", "-q", "-m", msg)
    return run("rev-parse", "HEAD")


run("init", "-q", "-b", "main")
base = commit("test('a', () => { slow(); });\n", "base")
fast = commit("test('a', () => { fast(); });\n", "faster")
skip = commit("test.skip('a', () => { fast(); });\n", "skipped")

state = os.path.join(home, ".amux", "cicd-audit", "opportunity-state.json")
os.environ["AMUX_SESSION"] = "cutter"
check(g.opportunity_leg(repo, base, skip) is None, "a server with no such work has no such leg")
os.makedirs(os.path.dirname(state))
os.makedirs(os.path.join(home, ".amux", "logs"), exist_ok=True)
with open(state, "w") as f:
    json.dump({"items": {"slow-1": {"work": {"worker": "cutter"}}, "slow-2": {}}}, f)
bad = g.opportunity_leg(repo, base, skip)
check(bad["verdict"] == "opportunity_refused" and "skips" in bad["findings"][0], "its worker cannot land a skipped test: %r" % bad)
check(bad["verdict"] in g.BLOCKING and g.revert_blocks_first({"opportunity": bad}), "... which blocks the land before the slow legs")
check(g.opportunity_leg(repo, base, fast)["verdict"] == "opportunity_ok", "a faster test lands")
os.environ["AMUX_SESSION"] = "someone"
check(g.opportunity_leg(repo, base, skip) is None, "another worker is not held to it")
os.environ["AMUX_SESSION"] = "cutter"
with open(state, "w") as f:
    f.write("{ not json")
broken = g.opportunity_leg(repo, base, fast)
check(broken["verdict"] == "opportunity_unmeasured" and broken["verdict"] in g.BLOCKING, "a record that cannot be read is not a pass")

print("%d failed" % fails)
sys.exit(1 if fails else 0)
