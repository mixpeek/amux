#!/usr/bin/env python3
"""The push hook's _gate_already_ran: a push skips the pushed-commit checks only
when the land gate's passing receipt holds every commit in it."""
import importlib.machinery
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
loader = importlib.machinery.SourceFileLoader("pre_push", os.path.join(HERE, "git-hooks", "pre-push"))
spec = importlib.util.spec_from_loader("pre_push", loader)
hook = importlib.util.module_from_spec(spec)
sys.dont_write_bytecode = True
loader.exec_module(hook)
hook._audit = lambda *a: None
fails = 0


def check(name, want, got):
    global fails
    print(("ok   " if want == got else "FAIL ") + name)
    fails += want != got


with tempfile.TemporaryDirectory(prefix="push-once.") as d:
    env = dict(os.environ, GIT_CONFIG_GLOBAL="/dev/null", GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t",
               GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t")
    os.environ["AMUX_LAND_GATE_HOME"] = os.path.join(d, "gate")
    os.environ.pop("AMUX_PUSH_HOOKS_ALWAYS", None)
    receipts = os.path.join(d, "gate", "receipts")
    os.makedirs(receipts)
    os.chdir(d)

    def git(*a, stdin=None):
        return subprocess.run(["git", *a], input=stdin, env=env, capture_output=True, text=True, check=True).stdout.strip()

    git("init", "-qb", "main", "repo")
    os.chdir("repo")

    def commit(name, text):
        with open(name, "w") as f:
            f.write(text)
        git("add", name)
        git("commit", "-qm", name)
        return git("rev-parse", "HEAD")

    base = commit("base", "0\n")
    a, b = commit("a", "1\n"), commit("b", "2\n")
    pid = lambda c: git("patch-id", "--stable", stdin=git("show", c) + "\n").split()[0]

    def receipt(ids, ok=True, leg="push_hooks_pass", age=0):
        for f in os.listdir(receipts):
            os.remove(os.path.join(receipts, f))
        p = os.path.join(receipts, "r.json")
        with open(p, "w") as f:
            json.dump({"pass": ok, "commit_patch_ids": ids, "legs": {"push_hooks": {"verdict": leg, "measured": leg != "push_hooks_unmeasured"}}}, f)
        os.utime(p, (time.time() - age,) * 2)

    push = [(b, base, ["a", "b"])]
    check("no receipt: the checks run", False, hook._gate_already_ran(push))
    receipt([pid(a), pid(b)])
    check("both commits in a passing receipt: not run again", True, hook._gate_already_ran(push))
    os.environ["AMUX_PUSH_HOOKS_ALWAYS"] = "1"
    check("AMUX_PUSH_HOOKS_ALWAYS=1 runs them", False, hook._gate_already_ran(push))
    del os.environ["AMUX_PUSH_HOOKS_ALWAYS"]
    receipt([pid(a)])
    check("one commit the gate never saw: run", False, hook._gate_already_ran(push))
    receipt([pid(a), pid(b)], ok=False)
    check("a failing receipt: run", False, hook._gate_already_ran(push))
    receipt([pid(a), pid(b)], leg="push_hooks_unmeasured")
    check("a receipt whose checks were not measured: run", False, hook._gate_already_ran(push))
    receipt([pid(a), pid(b)], age=2 * 86400)
    check("a receipt from two days ago: run", False, hook._gate_already_ran(push))
    receipt([pid(a), pid(b)])
    with open("b", "w") as f:
        f.write("3\n")
    git("commit", "-qam", "b", "--amend")
    check("a commit edited after its gate: run", False, hook._gate_already_ran([(git("rev-parse", "HEAD"), base, [])]))
    # The same patches on a main that moved: what a land pushes.
    git("checkout", "-q", "--detach", base)
    moved = commit("other", "9\n")
    git("cherry-pick", a, b)
    check("the same commits rebased onto a newer main: not run again", True,
          hook._gate_already_ran([(git("rev-parse", "HEAD"), moved, [])]))
    check("a push of nothing is not covered", False, hook._gate_already_ran([(moved, moved, [])]))
    with open(os.path.join(receipts, "r.json"), "w") as f:
        f.write("{")
    check("an unreadable receipt: run", False, hook._gate_already_ran([(git("rev-parse", "HEAD"), moved, [])]))

print("test-pre-push-receipt: " + ("all checks passed" if not fails else "FAILED (%d)" % fails))
sys.exit(1 if fails else 0)
