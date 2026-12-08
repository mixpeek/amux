#!/usr/bin/env python3
"""GitHub #526: the land gate's Rust leg on a strained host, and assets
compiled into a crate.

- A non-Rust file under a crate's src/ that a module includes with
  include_str!/include_bytes! runs that module's tests, not the crate's whole
  unit suite; one nothing includes still runs the whole suite.
- The wait before building holds while `amux resources` reports the host
  strained, even with load per core under the limit, and runs anyway when the
  budget is spent; an unmeasured level never holds it."""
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


g.LOG = os.path.join(tempfile.mkdtemp(), "land.log")
tree = tempfile.mkdtemp()
src = os.path.join(tree, "crates", "srv", "src", "api")
os.makedirs(src)
with open(os.path.join(src, "vault.rs"), "w") as f:
    f.write('const FILL: &str = include_str!("vault_fill.js");\n')
with open(os.path.join(src, "other.rs"), "w") as f:
    f.write("pub fn x() {}\n")
pkgs = {"srv": "amux-server"}

expr, _ = g.rust_filter(["crates/srv/src/api/vault_fill.js"], pkgs, tree)
check("test(/^api::vault::/)" in expr, "an included asset runs its includer's tests: " + expr)
check("(package(=amux-server) & kind(lib))" not in expr.split(" | "), "and not the crate's whole unit suite")
expr2, _ = g.rust_filter(["crates/srv/src/api/orphan.css"], pkgs, tree)
check("(package(=amux-server) & kind(lib))" in expr2.split(" | "), "an asset nothing includes still runs the whole suite")
with open(g.LOG) as f:
    check("verdict=rust_asset_scoped asset=src/api/vault_fill.js includers=api::vault" in f.read(), "the scoping is logged")

with open(g.LOG) as f:
    check(f.read().count("verdict=rust_asset_scoped asset=src/api/vault_fill.js") == 1, "the scoping is logged once per asset")

# Any shape `amux resources --json` prints reads as a level or "unmeasured", never a crash.
real_run = g.subprocess.run
for out in ["null", "[]", "42", '{"pressure": "recovering"}', '{"pressure": {"measured": true, "level": 3}}', "not json",
            '{"pressure": {"measured": true, "level": "strained"}}']:
    g.subprocess.run = lambda *a, _o=out, **k: type("R", (), {"stdout": _o})()
    try:
        lv = g.memory_level()
    except Exception as e:  # noqa: BLE001
        lv = "raised %r" % e
    want = "strained" if "strained" in out else "unmeasured"
    check(lv == want, "memory_level reads %s as %s (got %s)" % (out, want, lv))
g.subprocess.run = real_run

os.environ["AMUX_LAND_GATE_MAX_LOAD_PER_CORE"] = "1000"
os.environ["AMUX_LAND_GATE_LOAD_WAIT_S"] = "0"
g.time.sleep = lambda s: None
g.memory_level = lambda: "strained"
r = g.wait_for_load()
check(r["verdict"] == "load_ran_anyway" and r["pressure"] == "strained", "a strained host is waited on, then run anyway: %s" % r)
g.memory_level = lambda: "unmeasured"
r = g.wait_for_load()
check(r["verdict"] == "load_ok", "an unmeasured level never holds the gate: %s" % r)
g.memory_level = lambda: "ok"
r = g.wait_for_load()
check(r["verdict"] == "load_ok" and r["pressure"] == "ok", "an ok host builds at once: %s" % r)
check(g.RUST_TIMEOUT_S >= 5400 or "AMUX_LAND_GATE_RUST_TIMEOUT_S" in os.environ, "the Rust leg's default timeout covers the measured 4087s")

sys.exit(1 if fails else 0)
