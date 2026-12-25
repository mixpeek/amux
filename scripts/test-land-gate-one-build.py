#!/usr/bin/env python3
"""A land check with its machine to itself compiles once (AMUX_LAND_GATE_ONE_BUILD=1), and main's
checkout never shares a target with the change's.

- One cargo build makes the unit tests, the integration tests and the e2e server, for the same
  packages whatever changed, so no library is compiled again under other features.
- The e2e leg starts that server only when the build succeeded, in the same checkout, and linked it.
- A checkout kept between checks rewrites only the files whose bytes changed: cargo reads file times."""
import json
import os
import subprocess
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


tmp = tempfile.mkdtemp()
g.LOG = os.path.join(tmp, "land.log")
tree, target = os.path.join(tmp, "tree"), os.path.join(tmp, "target")


def write(path, text="", mode=0o644):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)
    os.chmod(path, mode)


write(tree + "/Cargo.toml", '[workspace]\nmembers = [\n  "crates/srv",\n  "crates/core",\n]\n')
for d, name in (("srv", "amux-server"), ("core", "amux-core"), ("stray", "stray")):
    write("%s/crates/%s/Cargo.toml" % (tree, d), '[package]\nname = "%s"\n' % name)
    write("%s/crates/%s/src/lib.rs" % (tree, d))
write(tree + "/crates/srv/tests/route_table.rs")
write(tree + "/crates/core/tests/core_only.rs")
os.environ.update(AMUX_LAND_GATE_TARGET=target, AMUX_LAND_GATE_BASE_TARGET=target + "-base")
g.SAFE_CARGO = "/nonexistent"
g.git = lambda *a, **k: "crates/srv/src/x.rs"
ran, rc, links = [], {"test": 0}, {"server": True, "slow": False, "early": None}


def artifact(name, kind, exe, test=False):
    return json.dumps({"reason": "compiler-artifact", "target": {"name": name, "kind": [kind]}, "profile": {"test": test}, "executable": exe}) + "\n"


def fake_sh(cmd, cwd=None, env=None, timeout=0, check=False):
    out = None
    if cmd[0] == "bash":  # the build, its artifact lines sent to a file
        out, cmd = cmd[4], cmd[5:]
    ran.append((cmd[1:], env["CARGO_TARGET_DIR"]))
    if out and links["server"]:
        exe = env["CARGO_TARGET_DIR"] + "/debug/amux-server"
        write(exe, "x", 0o755)
        with open(out, "a") as f:
            f.write(artifact("amux-server", "lib", None) + artifact("amux-server", "bin", exe + "-harness", test=True)
                    + artifact("other", "bin", exe) + artifact("amux-server", "bin", exe))
        if links["slow"]:
            links["early"] = g._server["ready"].wait(5)  # the harness is still compiling here
    return types.SimpleNamespace(returncode=rc.get(cmd[1], 0), stdout="     Summary [ 1s] 1 test run\n", stderr="")


g.sh = fake_sh
UNIT_AND_ROUTES = "(package(=amux-server) & binary(=route_table)) | (package(=amux-server) & kind(lib) & test(/^x::/))"


def fresh():
    ran.clear()
    g._server.update(ready=threading.Event(), tree=None, path=None)


os.environ.pop("AMUX_LAND_GATE_ONE_BUILD", None)
fresh()
g.nextest(tree, UNIT_AND_ROUTES)
check(ran[0][0] == ["test", "--no-run", "-p", "amux-server", "--lib"], "off by default: the harness is still built alone first")

os.environ["AMUX_LAND_GATE_ONE_BUILD"] = "1"
fresh()
g.nextest(tree, UNIT_AND_ROUTES)
scope = ["-p", "amux-core", "-p", "amux-server", "--lib", "--test", "route_table"]
check([c[0][0] for c in ran] == ["test", "nextest"], "one build, then the run: %s" % [c[0][:2] for c in ran])
check(ran[0][0] == ["test", "--no-run", "--timings", "--message-format=json-render-diagnostics", *scope], "for every member package: %s" % ran[0][0])
check(ran[1][0][2:2 + len(scope)] == scope, "and the run asks for exactly what was built")
check(g._server["ready"].is_set() and g.e2e_server(tree, "b") == ({"AMUX_E2E_SERVER_BIN": target + "/debug/amux-server"}, "shared"),
      "the e2e leg starts the server that build linked")
check(len(ran) == 2, "and compiles nothing")
fresh()
g.nextest(tree, g.by_test_expr(["amux-server::route_table a"]))
check(ran[0][0][4:] == ["-p", "amux-core", "-p", "amux-server", "--test", "route_table"], "a rerun keeps the packages: %s" % ran[0][0])

links["slow"] = True
fresh()
g.nextest(tree, UNIT_AND_ROUTES)
check(links["early"] is True, "it is handed over while the rest of the build is still running")
links["slow"] = False
for label, setup, expr in (
        ("a build that failed before linking it", lambda: (rc.update(test=101), links.update(server=False)), UNIT_AND_ROUTES),
        ("a build with no server test in it", lambda: rc.update(test=0), "(package(=amux-core) & binary(=core_only))")):
    fresh()
    setup()
    g.nextest(tree, expr)
    ran.clear()
    _, how = g.e2e_server(tree, "b")
    check(ran and ran[0][0][:1] == ["build"] and how == "built", "%s hands over no server; the e2e leg builds its own" % label)
rc["test"], links["server"] = 0, True
fresh()
t = threading.Timer(0.3, g._server["ready"].set)
t.start()
g.e2e_server(tree, "b")
check(not t.is_alive() and ran, "with no Rust build at all, the e2e leg waits only until that is known")

base = os.path.join(tmp, "tree-base")
os.symlink(tree, base)
g._base_trees.add(base)
fresh()
g.nextest(base, g.by_test_expr(["amux-server::route_table a"]))
check({c[1] for c in ran} == {target + "-base"}, "main's checkout builds in its own target")
check(g._server["path"] is None, "and never hands its server to the change's e2e")
fresh()
env, how = g.e2e_server(base, None)
check(ran == [(["build", "-p", "amux-server"], target + "-base")] and how == "built" and env["AMUX_E2E_SERVER_BIN"].startswith(target + "-base/"),
      "main's server, when a browser failure is judged, comes from main's target")
os.environ.pop("AMUX_LAND_GATE_BASE_TARGET")
check(g.target_dir(base) == target, "with no target named for it, main's checkout uses the shared one as before")

# compose() on a real repository: a file two checks have in common is written once.
import importlib  # noqa: E402
g = importlib.reload(g)
g.LOG = os.path.join(tmp, "land.log")
repo, kept = os.path.join(tmp, "repo"), os.path.join(tmp, "kept")
for k in [k for k in os.environ if k.startswith("GIT_")]:
    os.environ.pop(k)


def git(*a):
    return subprocess.run(["git", "-C", repo, "-c", "user.name=t", "-c", "user.email=t@t", "-c", "core.hooksPath=/dev/null", *a],
                          check=True, capture_output=True, text=True).stdout.strip()


subprocess.run(["git", "init", "-q", repo], check=True)
write(repo + "/same.rs", "main")
write(repo + "/other.rs", "main")
git("add", "."), git("commit", "-qm", "main")
main = git("rev-parse", "HEAD")
write(repo + "/same.rs", "change")
git("commit", "-qam", "one")
one = git("rev-parse", "HEAD")
write(repo + "/other.rs", "change")
git("commit", "-qam", "two")
two = git("rev-parse", "HEAD")
g.compose(repo, kept, main, one, main)
old = 1_000_000_000
for f in ("same.rs", "other.rs"):
    os.utime(os.path.join(kept, f), (old, old))
git("-C", kept, "update-index", "-q", "--refresh")
g.compose(repo, kept, main, two, main)
times = {f: os.path.getmtime(os.path.join(kept, f)) for f in ("same.rs", "other.rs")}
check(times["same.rs"] == old, "a file with the same bytes keeps its time")
check(times["other.rs"] > old and open(kept + "/other.rs").read() == "change", "a file with new bytes gets a new time")
g.compose(repo, kept, main, one, main)
check(open(kept + "/other.rs").read() == "main" and os.path.getmtime(kept + "/other.rs") > old, "and so does one that goes back")

print("test-land-gate-one-build:", "PASS" if not fails else "%d FAILED" % fails)
sys.exit(1 if fails else 0)
