#!/usr/bin/env python3
"""A land check fits the memory it is given, and running out of it is never the change's failure.

- With room, the library and its unit tests compile at once. In a pod that shares its node, a build
  from nothing compiles them one after the other, and so does one that was stopped for memory.
- When the kernel killed a process during the check, a leg that failed reads unmeasured."""
import json
import os
import sys
import tempfile
import types

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(HERE, "scripts"))
import land_gate as g  # noqa: E402

fails = 0


def check(cond, label):
    global fails
    print(("ok   " if cond else "FAIL ") + label)
    fails += 0 if cond else 1


tmp = tempfile.mkdtemp()
g.LOG = os.path.join(tmp, "land.log")
STOP = json.dumps({"event": "cargo_budget_stopped", "reason": "memory"})
SCOPE = ["-p", "amux-server", "--lib", "--test", "route_table"]
ran, stops = [], [0]


def fake_sh(cmd, **kw):
    ran.append("--lib" in cmd)
    stops[0] -= 1
    return types.SimpleNamespace(returncode=124 if stops[0] >= 0 else 0, stdout="", stderr=STOP if stops[0] >= 0 else "")


g.sh = fake_sh


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


tree, target = os.path.join(tmp, "tree"), os.path.join(tmp, "target")
os.makedirs(target)
write(tree + "/Cargo.lock", "main")
write(tree + "/crates/srv/Cargo.toml", "[package]")


def build(mem, stopped=0, scope=SCOPE):
    ran.clear()
    stops[0] = stopped
    os.environ["AMUX_LAND_GATE_MEM_MB"] = str(mem)
    g.build_once(["cargo"], tree, {"CARGO_TARGET_DIR": target}, list(scope), 600)
    return list(ran)


check(build(49152) == [True], "with a node to itself, even a build from nothing is one step")
os.unlink(os.path.join(target, g.BUILT))
check(build(27648) == [False, True], "on a shared node a build from nothing leaves the unit tests for after the library")
check(build(27648) == [True], "the next one with the same manifests reuses it and is one step")
write(tree + "/Cargo.lock", "a new dependency")
check(build(27648, stopped=9) == [False], "another Cargo.lock reuses nothing of ours, however warm the slot")
check(build(27648) == [False, True], "and a build that failed left nothing to count on")
write(tree + "/Cargo.lock", "main")
check(build(27648) == [True], "back on main's lock, main's data is still there")
check(build(27648, stopped=1) == [True, False, True], "a build stopped for memory goes on one compile at a time")
check(build(27648, stopped=9) == [True, False], "and is not tried for ever")
write(tree + "/crates/srv/Cargo.toml", "[package]\nfeature")
check(build(27648, scope=["-p", "amux-core", "--lib"]) == [True], "unit tests alone have nothing to wait for")


def legs():
    return {"rust": {"verdict": "rust_fail", "secs": 9, "failing": ["x"]}, "e2e": {"verdict": "e2e_pass", "secs": 3},
            "revert": {"verdict": "revert_missing"}, "push_hooks": {"verdict": "push_hooks_fail", "secs": 1}}


l = legs()
check(g.out_of_memory(l, 0, 2) and l["rust"]["verdict"] == "rust_unmeasured" and "out_of_memory" in l["rust"]["why_unmeasured"], "a failure beside a kernel kill is unmeasured")
check(l["push_hooks"]["verdict"] in g.BLOCKING and l["e2e"]["verdict"] == "e2e_pass" and l["revert"]["verdict"] == "revert_missing", "it still blocks; what passed, and what ran nothing, stays")
for before, after in ((3, 3), (None, 5), (0, None)):
    l = legs()
    check(not g.out_of_memory(l, before, after) and l == legs(), "no new kill (%s, %s): the failure stands" % (before, after))

print("test-land-gate-memory:", "PASS" if not fails else "%d FAILED" % fails)
sys.exit(1 if fails else 0)
