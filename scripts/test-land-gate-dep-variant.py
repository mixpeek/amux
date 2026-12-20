#!/usr/bin/env python3
"""A change that edits a Cargo manifest builds in its own clone of the gate's
shared target, and the clone is gone when the gate ends (Mac disk RCA
20261220-011357: one such change kept a second 31 GB set of test binaries in
the shared target). Runs the shipped dep_variant_target and drop_variant_target
against a throwaway target under a temporary HOME."""
import fcntl
import os
import sys
import tempfile

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GATE = os.environ.get("LAND_GATE_UNDER_TEST", os.path.join(HERE, "scripts"))
fails = 0


def check(cond, label):
    global fails
    print(("ok   " if cond else "FAIL ") + label)
    fails += 0 if cond else 1


with tempfile.TemporaryDirectory() as home:
    os.environ["HOME"] = home
    for k in ("AMUX_LAND_GATE_TARGET",):
        os.environ.pop(k, None)
    sys.path.insert(0, GATE)
    import land_gate as g

    shared = os.path.join(home, "shared-target")
    os.makedirs(os.path.join(shared, "debug", "deps"))
    open(os.path.join(shared, "debug", "deps", "calls-1111111111111111"), "w").write("main's binary")
    open(os.path.join(shared, "debug", ".cargo-lock"), "w").close()
    os.environ["AMUX_LAND_GATE_TARGET"] = shared
    logf = os.path.join(home, ".amux", "logs", "land-gate.log")

    def logged(verdict):
        return os.path.exists(logf) and ("verdict=" + verdict) in open(logf).read()

    print("1. a change with no Cargo manifest builds in the shared target")
    check(g.dep_variant_target("lane", ["crates/amux-server/src/api/x.rs", "Cargo.md"]) is None, "no clone")
    check(g.target_dir() == shared, "builds still go to the shared target")

    if sys.platform != "darwin":
        print("SKIP: clone cases need APFS clonefile (macOS); elsewhere the gate logs land_gate_dep_variant_shared")
        sys.exit(1 if fails else 0)

    print("2. a Cargo.toml change builds in a clone, and the clone is dropped after")
    dst = g.dep_variant_target("lane", ["crates/amux-server/Cargo.toml", "Cargo.lock"])
    check(bool(dst) and dst != shared, "a clone was made")
    check(g.target_dir() == dst, "builds go to the clone")
    check(os.path.isfile(os.path.join(dst, "debug", "deps", "calls-1111111111111111")), "the clone starts warm")
    open(os.path.join(dst, "debug", "deps", "calls-2222222222222222"), "w").write("the change's binary")
    check(not os.path.exists(os.path.join(shared, "debug", "deps", "calls-2222222222222222")),
          "the change's build never reaches the shared target")
    check(logged("land_gate_dep_variant_target"), "the clone is logged")
    g.drop_variant_target()
    check(not os.path.exists(dst), "the clone is deleted when the gate ends")
    check(g.target_dir() == shared, "builds go back to the shared target")
    check(logged("land_gate_dep_variant_dropped"), "the drop is logged")
    g.drop_variant_target()
    check(os.path.isfile(os.path.join(shared, "debug", "deps", "calls-1111111111111111")),
          "a second drop is a no-op and the shared target is untouched")

    print("3. while cargo holds the shared target, the gate waits, then builds there rather than copy a half-written file")
    held = open(os.path.join(shared, "debug", ".cargo-lock"), "a")
    fcntl.flock(held, fcntl.LOCK_EX)
    check(g.dep_variant_target("lane", ["Cargo.lock"], lock_wait_s=0.3) is None, "no clone under a busy lock")
    check(g.target_dir() == shared, "builds go to the shared target")
    check(logged("land_gate_dep_variant_shared reason=lock_busy"), "the fallback is logged")
    held.close()

    print("4. a clone left by a gate killed before its cleanup is replaced, not reused")
    stale = g.gate_tree("lane", "-target")
    os.makedirs(os.path.join(stale, "debug"), exist_ok=True)
    open(os.path.join(stale, "debug", "stale"), "w").write("x")
    dst = g.dep_variant_target("lane", ["Cargo.lock"])
    check(dst == stale and not os.path.exists(os.path.join(dst, "debug", "stale")), "the leftover is gone")
    g.drop_variant_target()
    check(not os.path.exists(stale), "and the new clone is dropped")

print("FAIL: %d check(s)" % fails if fails else "PASS: land gate dependency-variant target")
sys.exit(1 if fails else 0)
