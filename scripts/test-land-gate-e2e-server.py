#!/usr/bin/env python3
"""The land gate's e2e server (owner, 2026-12-12: "speed up the cicd").

- A change with nothing the server compiles (dashboard static files, e2e
  specs, site, scripts, docs) is served by the prebuilt server from main,
  reading the composed tree's dashboard from disk: no server build.
- A change to Rust, Cargo files or a crate's other inputs builds the server
  once in the composed tree with the Rust leg's target dir.
- The e2e leg and the Rust leg run at once (main), and the base tree they
  may both ask for is created once."""
import os
import sys
import tempfile
import threading
import types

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

for f, want in (("crates/amux-dashboard/static/app.js", False), ("crates/amux-dashboard/static/app.css", False),
                ("e2e/dictation-dock.spec.ts", False), ("site/index.html", False), ("scripts/land_gate.py", False),
                ("crates/amux-server/src/api/dictation.rs", True), ("crates/amux-dashboard/build.rs", True),
                ("crates/amux-server/migrations/0200_x.sql", True), ("Cargo.lock", True), ("Cargo.toml", True)):
    check(bool(g.SERVER_INPUT.match(f)) == want, "%s %s the server" % (f, "is compiled into" if want else "is not compiled into"))

g.PREBUILT_SERVER = sys.executable   # any executable stands in for main's server
diff = []
g.git = lambda *a, **k: "\n".join(diff)
built = []


def fake_sh(cmd, **kw):
    built.append(cmd)
    return types.SimpleNamespace(returncode=1, stdout="", stderr="")


g.sh = fake_sh

diff[:] = ["crates/amux-dashboard/static/app.js", "e2e/dictation-dock.spec.ts"]
env, how = g.e2e_server(tree, "base")
check(how == "prebuilt" and env.get("AMUX_E2E_SERVER_BIN") == sys.executable, "a dashboard-only change uses main's server: %s" % how)
check(env.get("AMUX_DASHBOARD_DIR") == os.path.join(tree, "crates", "amux-dashboard", "static"),
      "and serves the composed tree's dashboard")
check(not built, "and builds nothing")

diff[:] = ["crates/amux-dashboard/static/app.js", "crates/amux-server/src/api/dictation.rs"]
env, how = g.e2e_server(tree, "base")
check(built and built[-1][-3:] == ["build", "-p", "amux-server"], "a Rust change builds the server: %s" % (built[-1:] or "nothing"))
check(how == "build_failed" and env == {}, "and a failed build is said, never served from main: %s" % how)

g.PREBUILT_SERVER = "/nonexistent/amux-server-rs"
built.clear()
diff[:] = ["crates/amux-dashboard/static/app.js"]
env, how = g.e2e_server(tree, "base")
check(how != "prebuilt" and built, "with no prebuilt server it builds one")

# Two gates at once: each takes a block of ports nobody has, and one that loses
# the race to another run tries again. Any other empty run is still the answer.
real_free, real_once = g.port_free, g.playwright_once
g.port_free = lambda p: not 18823 + 300 <= p < 18823 + 860
check(g.e2e_port_offset() == 870, "a taken block is passed over")
g.port_free = lambda p: True
offs = sorted({g.e2e_port_offset() for _ in range(600)})
check(len(offs) > 1 and min(b - a for a, b in zip(offs, offs[1:])) >= 30, "no two blocks share a port")
for said, want in (("Error: https://localhost:19523/health is already used", 3), ("playwright ran no tests", 1)):
    tries = []
    g.playwright_once = lambda *a: tries.append(1) or (None, said, 0)
    check(g.playwright(tree, ["x"])[0] is None and len(tries) == want, "%r is tried %d time(s) and stays unmeasured" % (said[:40], want))
tries = []
g.playwright_once = lambda *a: tries.append(1) or ((None, "is already used", 0) if len(tries) == 1 else ({"unexpected": ["t"]}, {}, 1))
check(g.playwright(tree, ["x"])[0] == {"unexpected": ["t"]}, "a failure on the second ports is still a failure")
g.port_free, g.playwright_once = real_free, real_once

# main runs the e2e leg beside the Rust leg: the source says so, and both
# legs are started before either is joined.
src = open(os.path.join(HERE, "scripts", "land_gate.py")).read()
i_side = src.find("ts = threading.Thread(target=do_side)")
i_rust = src.find('legs["rust"] = {"verdict": "rust_skipped"')
i_join = src.find("ts.join()")
check(0 < i_side < i_rust < i_join, "the e2e leg starts before the Rust leg runs and is joined after it")
check("with base_lock:" in src, "the base tree both legs may ask for is made under a lock")

# The Rust leg runs the integration binaries a change can reach, not all of them.
rt = tempfile.mkdtemp()
os.makedirs(os.path.join(rt, "crates", "srv", "src", "api"))
os.makedirs(os.path.join(rt, "crates", "srv", "tests"))
for name, body in (("speech", "fn t() { let _ = \"/api/dictation/dict\"; }"), ("boards", "fn t() { board(); }"),
                   ("route_table", "fn t() {}"), ("raw_status_write_guard", "fn t() {}")):
    open(os.path.join(rt, "crates", "srv", "tests", name + ".rs"), "w").write(body)
open(os.path.join(rt, "crates", "srv", "tests", "crm_api.rs"), "w").write("fn t() {}")
open(os.path.join(rt, "crates", "srv", "tests", "rooms.rs"), "w").write("use amux_server::api::rt::Room;")
pk = {"srv": "amux-server"}
expr, _ = g.rust_filter(["crates/srv/src/api/crm.rs"], pk, rt)
check("(package(=amux-server) & binary(=crm_api))" in expr, "a short module (crm.rs) runs the binary named after it: " + expr)
expr, _ = g.rust_filter(["crates/srv/src/api/rt.rs"], pk, rt)
check("(package(=amux-server) & binary(=rooms))" in expr, "and a binary naming a short module (rt) as a word")
expr, _ = g.rust_filter(["crates/srv/src/api/dictation.rs"], pk, rt)
sel = set(c for c in expr.split(" | "))
check("(package(=amux-server) & binary(=speech))" in sel, "a binary naming the changed module runs: " + expr)
check("(package(=amux-server) & binary(=route_table))" in sel and "(package(=amux-server) & binary(=raw_status_write_guard))" in sel,
      "the contract binaries run")
check("(package(=amux-server) & binary(=boards))" not in sel and "kind(test)" not in expr, "an unrelated binary is left to CI")
for whole in ("crates/srv/src/api/mod.rs", "crates/srv/Cargo.toml", "crates/srv/build.rs"):
    expr, _ = g.rust_filter([whole], pk, rt)
    check("(package(=amux-server) & kind(test)" in expr, "%s runs every integration binary" % whole)
expr, _ = g.rust_filter(["crates/srv/src/api/dictation.rs", "crates/srv/tests/boards.rs"], pk, rt)
check("(package(=amux-server) & binary(=boards))" in expr, "a changed test file always runs")

print("test-land-gate-e2e-server:", "PASS" if not fails else "%d FAILED" % fails)
sys.exit(1 if fails else 0)
