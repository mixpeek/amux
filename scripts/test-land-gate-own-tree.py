#!/usr/bin/env python3
"""Two land gates of one lane never share a checkout. On 2026-12-18 a lane's
second gate reset the tree its first was testing in, so the first judged code it
was not given. Runs the shipped gate() on a small repository: while gate one is
in its tree, gate two starts, composes its own change and ends."""
import os
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GATE = os.environ.get("LAND_GATE_UNDER_TEST", os.path.join(HERE, "scripts"))

CHILD = r'''
import argparse, os, subprocess, sys
sys.path.insert(0, os.environ["LAND_GATE_DIR"])
import land_gate as g
head, second = sys.argv[1], (sys.argv[2:] or [None])[0]
seen = {}
def legs_start():
    """Where the slow legs begin: the change is composed and its tests come next."""
    tree = seen["tree"]
    seen["before"] = sorted(f for f in os.listdir(tree) if f.endswith(".txt"))
    if second:
        r = subprocess.run([sys.executable, __file__, second], capture_output=True, text=True)
        print(r.stdout, end=""); sys.stderr.write(r.stderr)
    seen["after"] = sorted(f for f in os.listdir(tree) if f.endswith(".txt"))
    return {"verdict": "load_ok"}
real = g.compose
def compose(repo, tree, *a):
    seen["tree"] = tree
    return real(repo, tree, *a)
g.compose, g.wait_for_load = compose, legs_start
g.load_tiers = lambda repo: ({}, "test")
g.tier_for = lambda *a: "standard"
g.owner_leg = lambda *a, **k: {"verdict": "owner_not_needed"}
g.revert_leg = lambda *a, **k: {"verdict": "revert_ok", "missing": []}
g.checks_leg = lambda *a, **k: {"verdict": "checks_pass"}
g.push_hooks_leg = lambda *a, **k: {"verdict": "push_hooks_pass"}
g.render = lambda legs: ""
g.gate(argparse.Namespace(head=head, no_rust="test", no_e2e="test", no_review="test", model="", json=False))
print("SEEN", head[:7], os.path.basename(seen["tree"]), ",".join(seen["before"]), ",".join(seen["after"]))
'''

fails = 0


def check(cond, label):
    global fails
    print(("ok   " if cond else "FAIL ") + label)
    fails += 0 if cond else 1


with tempfile.TemporaryDirectory() as d:
    env = {k: v for k, v in os.environ.items() if not k.startswith(("GIT_", "AMUX_"))}
    env.update(HOME=d, AMUX_SESSION="lane-a", LAND_GATE_DIR=GATE, GIT_CONFIG_GLOBAL=os.devnull, GIT_AUTHOR_NAME="t",
               GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t")
    repo = os.path.join(d, "repo")

    def git(*a):
        return subprocess.run(["git", "-C", repo, *a], env=env, check=True, capture_output=True, text=True).stdout.strip()
    subprocess.run(["git", "init", "-q", "--bare", "-b", "main", os.path.join(d, "o.git")], env=env, check=True)
    subprocess.run(["git", "clone", "-q", os.path.join(d, "o.git"), repo], env=env, check=True, capture_output=True)

    def commit(name, parent=None):
        if parent:
            git("checkout", "-q", "--detach", parent)
        open(os.path.join(repo, name), "w").write(name)
        git("add", name)
        git("commit", "-qm", name)
        return git("rev-parse", "HEAD")
    main = commit("main.txt")
    git("push", "-q", "origin", "HEAD:main")
    one, two = commit("one.txt", main), commit("two.txt", main)
    script = os.path.join(d, "child.py")
    open(script, "w").write(CHILD)

    def run(*heads):
        r = subprocess.run([sys.executable, script, *heads], cwd=repo, env=env, capture_output=True, text=True, timeout=120)
        got = {l.split()[1]: l.split()[2:] for l in r.stdout.splitlines() if l.startswith("SEEN")}
        if len(got) != len(heads):
            print(r.stdout[-1500:], r.stderr[-1500:])
        return got
    got = run(one, two)
    a, b = got.get(one[:7]), got.get(two[:7])
    check(bool(a and b), "both gates ran")
    if a and b:
        check(a[1] == a[2] == "main.txt,one.txt", "gate one still holds its own change after gate two ran: %s" % a[2])
        check(b[1] == b[2] == "main.txt,two.txt", "gate two tested its own change: %s" % b[2])
        check(a[0] != b[0], "they used two checkouts: %s and %s" % (a[0], b[0]))
    alone = run(two).get(two[:7])
    check(bool(alone) and alone[0] == "lane-a", "a gate running alone uses the lane's own checkout, so its build stays warm")

print("land gate own tree: %d failed" % fails)
sys.exit(1 if fails else 0)
