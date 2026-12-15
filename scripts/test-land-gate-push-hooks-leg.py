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

# A check that raises once (a transient crash) is retried, and the others' results are kept.
FLAKY = """import os, sys
def _spa_gates(refs):
    flag = os.path.join(os.path.dirname(os.path.abspath(__file__)), "raised-once")
    if not os.path.exists(flag):
        open(flag, "w").close()
        sys.exit(1)
    return 0
def _harness_guard_gate(refs):
    return 0
def _script_tests_gate(refs):
    return 0
"""
t = tree_with_hook(FLAKY)
r = g.push_hooks_leg(t, t, "c0ffee", "base1", [])
check(r["verdict"] == "push_hooks_pass", "a check that raised once passes on the retry: %s" % r.get("verdict"))
shutil.rmtree(t)

# A check that raises every time is unmeasured, and the leg names the check and why.
BROKEN = FLAKY.replace("    if not os.path.exists(flag):\n        open(flag, \"w\").close()\n        sys.exit(1)\n",
                       "    raise RuntimeError(\"node_modules vanished\")\n")
t = tree_with_hook(BROKEN)
r = g.push_hooks_leg(t, t, "c0ffee", "base1", [])
check(r["verdict"] == "push_hooks_unmeasured" and "_spa_gates" in r.get("errors", {})
      and "node_modules vanished" in r.get("why_unmeasured", "") and r.get("ran", {}).get("_harness_guard_gate") == "pass",
      "a check that raises twice is unmeasured, named with its error, the others still reported: %s" % r.get("why_unmeasured"))
shutil.rmtree(t)

t = tree_with_hook(None)
r = g.push_hooks_leg(t, t, "c0ffee", "base1", [])
check(r["verdict"] == "push_hooks_unmeasured" and r["measured"] is False, "no hook in the tree is unmeasured")
shutil.rmtree(t)

t = tree_with_hook(HOOK.format(spa=0, tail="sys.exit(main())\n"))
r = g.push_hooks_leg(t, t, "c0ffee", "base1", [])
check(r["verdict"] == "push_hooks_unmeasured", "a hook that runs main on import is unmeasured, not a pass: %s" % r["verdict"])
check("push_hooks_unmeasured" in g.BLOCKING and "push_hooks_fail" in g.BLOCKING,
      "an unmeasured or failing push-hook leg blocks the land")
shutil.rmtree(t)

# The real hook imports without running its main, and has every check the leg names.
loader = importlib.machinery.SourceFileLoader("real_pre_push", os.path.join(HERE, "scripts", "git-hooks", "pre-push"))
spec = importlib.util.spec_from_loader("real_pre_push", loader)
m = importlib.util.module_from_spec(spec)
loader.exec_module(m)
check(all(callable(getattr(m, n, None)) for n in g.PUSH_HOOK_GATES), "the real pre-push defines every check the leg runs")

print("\nland gate push_hooks leg: %d failed" % fails)
sys.exit(1 if fails else 0)
