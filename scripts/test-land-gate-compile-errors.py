#!/usr/bin/env python3
"""A land whose tree does not compile says so: the compiler's first errors are on the rust leg, and it is
the change's failure when main compiles. Run 51826042755 (12-25) read "exited with code 101" and a list
of --test flags, whatever the other legs said."""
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


g.LOG = os.path.join(tempfile.mkdtemp(), "land.log")
g.SAFE_CARGO = "/nonexistent"
MINE = "   Compiling x\nerror[E0063]: missing field `a` in initializer\n --> src/l.rs:1:2\n  |\n\nerror: could not compile `x` (lib test) due to 1 previous error\n"
BASE = MINE.replace("E0063", "E0432").replace("missing field `a`", "unresolved import")
errs = g.compile_errors(MINE + " '--test=a'" * 900 + "` exited with code 101\n")
check(len(errs) == 1 and errs[0].startswith("error[E0063]") and "src/l.rs:1:2" in errs[0], "the first error and its place, whatever follows: %s" % errs)
check(g.compile_errors("error: test run failed\n") == [] and g.compile_errors("warning: x\nerror: could not compile `x`\n") == [], "a failed test run is no compile error")

ran, says = [], {}


def fake_sh(cmd, cwd=None, env=None, timeout=0, check=False):
    kind = "build" if cmd[0] == "bash" else cmd[1]
    ran.append((kind, cwd))
    rc, text = says.get(kind, (0, ""))
    return types.SimpleNamespace(returncode=rc, stdout="", stderr=text)


g.sh = fake_sh
g.build_scope = lambda expr, tree=None: ["-p", "amux-server", "--lib"]
g.steady_scope = lambda scope, tree: scope


def leg(one, **kw):
    ran.clear()
    says.clear()
    says.update(kw)
    os.environ["AMUX_LAND_GATE_ONE_BUILD"] = "1" if one else "0"
    return g.rust_leg_run("/change", "(package(=amux-server) & kind(lib))", [], lambda: "/main")


r = leg(True, build=(101, MINE))
check(r["verdict"] == "rust_fail" and r["failing"][0].startswith("does not compile: error[E0063]"), "main compiles: the change fails, by its first error")
check([k for k, _ in ran] == ["build", "check"] and ran[1][1] == "/main", "known from the one build and one check of main: %s" % ran)
r = leg(True, build=(101, MINE), check=(101, BASE))
check(r["verdict"] == "rust_unmeasured" and "main does not compile" in r["errors"][0] and "E0432" in r["errors"][0], "main does not compile either: unmeasured, and it names main's error")
r = leg(True, build=(101, MINE), check=(1, "no space left on device"))
check(r["verdict"] == "rust_unmeasured" and "E0063" in r["why_unmeasured"] and "no space" in r["base_unmeasured"], "main could not be checked: unmeasured, still with the change's error")
r = leg(False, nextest=(101, MINE))
check(r["verdict"] == "rust_unmeasured" and "E0063" in r["errors"][0] and "check" not in [k for k, _ in ran], "on a shared Mac main is not compiled for this, and the error is named")
r = leg(True, build=(101, "cargo was stopped"), nextest=(101, "cargo was stopped"))
check(r["verdict"] == "rust_unmeasured" and "errors" not in r and "stopped" in r["detail"], "a build that stopped for another reason is as before")

# The report a lane reads: every kind of errors a leg can carry is printed, none crashes it.
def report(rust, e2e):
    ok = {"verdict": "x_pass"}
    return g.render({"owner": {"verdict": "owner_not_needed"}, "revert": {"verdict": "revert_ok"}, "load": {"verdict": "load_ok"},
                     "rust": rust, "e2e": e2e, "checks": dict(ok, ran={}), "push_hooks": dict(ok, ran={}), "review": {"verdict": "review_pass"}})


said = report(leg(True, build=(101, MINE)), {"verdict": "e2e_fail", "failing": ["a.spec.ts > t"], "errors": {"a.spec.ts > t": "Error: gone"}})
check("does not compile: error[E0063]" in said and "Error: gone" in said, "the report names the compiler's error and a browser test's")
said = report(leg(True, build=(101, MINE), check=(101, BASE)), {"verdict": "e2e_none"})
check("main does not compile" in said and "E0432" in said, "the report says that main is what does not compile")

print("test-land-gate-compile-errors:", "PASS" if not fails else "%d FAILED" % fails)
sys.exit(1 if fails else 0)
