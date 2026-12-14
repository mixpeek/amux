#!/usr/bin/env python3
"""The land gate's push_hooks leg: it runs the pushed-commit checks
scripts/git-hooks/pre-push runs (the spa-gates suites, AF-561's harness guard,
the checks.yml script tests), from the composed tree's own hook. On 2026-12-13
a dashboard land passed the gate and the push was then refused for 14
outage-recovery tests the gate never ran. A failing hook check blocks; a hook
that cannot be read or does not finish is unmeasured, never a pass."""
import importlib.machinery
import importlib.util
import os
import shutil
import sys
import tempfile

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(HERE, "scripts"))
import land_gate as g  # noqa: E402

fails = 0


def check(cond, label):
    global fails
    print(("ok   " if cond else "FAIL ") + label)
    if not cond:
        fails += 1


def tree_with_hook(body):
    t = tempfile.mkdtemp(prefix="push-hooks-leg-")
    if body is not None:
        os.makedirs(os.path.join(t, "scripts", "git-hooks"))
        with open(os.path.join(t, "scripts", "git-hooks", "pre-push"), "w") as fh:
            fh.write(body)
    return t


HOOK = """import sys
SEEN = []
def _spa_gates(refs):
    sys.stderr.write("BLOCKED: spa %s\\n" % refs[0][0])
    return {spa}
def _harness_guard_gate(refs):
    return 0
def _script_tests_gate(refs):
    return 1 if refs[0][2] != ["crates/amux-dashboard/static/app.js"] else 0
def main():
    return 1
{tail}
"""
GUARDED = 'if __name__ == "__main__":\n    sys.exit(main())\n'

t = tree_with_hook(HOOK.format(spa=1, tail=GUARDED))
r = g.push_hooks_leg(t, t, "c0ffee", "base1", ["crates/amux-dashboard/static/app.js"])
check(r["verdict"] == "push_hooks_fail", "a failing hook check blocks: %s" % r["verdict"])
check(r.get("failing") == ["_spa_gates"], "it names the check that failed: %s" % r.get("failing"))
check("BLOCKED: spa c0ffee" in r.get("detail", ""), "the hook's own lines, run on the composed commit, travel with it")
shutil.rmtree(t)

t = tree_with_hook(HOOK.format(spa=0, tail=GUARDED))
r = g.push_hooks_leg(t, t, "c0ffee", "base1", ["crates/amux-dashboard/static/app.js"])
check(r["verdict"] == "push_hooks_pass" and r["n_considered"] == 3, "every hook check passing passes: %s" % r)
shutil.rmtree(t)

t = tree_with_hook(HOOK.format(spa=0, tail=GUARDED))
r = g.push_hooks_leg(t, t, "c0ffee", "base1", ["scripts/other.sh"])
check(r["verdict"] == "push_hooks_fail" and r["failing"] == ["_script_tests_gate"],
      "the changed files reach the hook's checks: %s" % r.get("failing"))
shutil.rmtree(t)

t = tree_with_hook(None)
r = g.push_hooks_leg(t, t, "c0ffee", "base1", [])
check(r["verdict"] == "push_hooks_unmeasured" and r["measured"] is False, "no hook in the tree is unmeasured")
shutil.rmtree(t)

t = tree_with_hook(HOOK.format(spa=0, tail="sys.exit(main())\n"))
r = g.push_hooks_leg(t, t, "c0ffee", "base1", [])
check(r["verdict"] == "push_hooks_unmeasured", "a hook that runs main on import is unmeasured, not a pass: %s" % r["verdict"])
shutil.rmtree(t)

# The real hook imports without running its main, and has every check the leg names.
loader = importlib.machinery.SourceFileLoader("real_pre_push", os.path.join(HERE, "scripts", "git-hooks", "pre-push"))
spec = importlib.util.spec_from_loader("real_pre_push", loader)
m = importlib.util.module_from_spec(spec)
loader.exec_module(m)
check(all(callable(getattr(m, n, None)) for n in g.PUSH_HOOK_GATES), "the real pre-push defines every check the leg runs")
check("push_hooks_fail" in open(os.path.join(HERE, "scripts", "land_gate.py")).read().split("blocking = {", 1)[1].split("}", 1)[0],
      "push_hooks_fail is a blocking verdict")

print("\nland gate push_hooks leg: %d failed" % fails)
sys.exit(1 if fails else 0)
