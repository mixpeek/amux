"""Scratch: for each `id sha sha ...` line, which Rust tests the change selects on the whole
tree of its last commit, asked of today's selector and of the one on main at the time."""
import importlib.util
import inspect
import json
import os
import subprocess
import sys

REPO, LIST, OUT = sys.argv[1:4]
TREE = REPO + "-tree"
HOME = REPO + "-home"
os.makedirs(HOME, exist_ok=True)
os.environ["HOME"] = HOME


def git(*a, at=REPO):
    r = subprocess.run(["git", "-C", at, *a], capture_output=True, text=True, errors="replace")
    if r.returncode:
        raise RuntimeError("git %s: %s" % (" ".join(a)[:80], r.stderr[-200:]))
    return r.stdout


def module(scripts, name):
    sys.path.insert(0, scripts)
    try:
        spec = importlib.util.spec_from_file_location(name, os.path.join(scripts, "land_gate.py"))
        m = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(m)
        m.LOG = os.path.join(HOME, name + ".log")
        return m
    finally:
        sys.path.remove(scripts)


def select(g, files):
    pk = g.crate_pkgs
    pkgs = pk(TREE) if inspect.signature(pk).parameters else pk()
    a = [files, pkgs, TREE][:len(inspect.signature(g.rust_filter).parameters)]
    r = g.rust_filter(*a)
    return (r[0] if isinstance(r, tuple) else r) or ""


git("worktree", "add", "-q", "-f", "--detach", TREE, "HEAD")
now = module(os.path.join(REPO, "scripts"), "gate_now")
old, out = {}, []
for line in open(LIST):
    i, *shas = line.split()
    rec = {"id": int(i), "shas": shas}
    try:
        files = sorted({f for s in shas for f in git("diff-tree", "--no-commit-id", "--name-only", "-r", "-m", "--first-parent", s).splitlines() if f})
        git("checkout", "-q", "-f", "--detach", shas[-1], at=TREE)
        for m in [now] + list(old.values()):
            for c in ("_src_cache", "_includers_cache"):
                if hasattr(m, c):
                    getattr(m, c).clear()
        rec["files"] = files
        rec["now"] = select(now, files)
        blob = git("rev-parse", shas[0] + "^:scripts/land_gate.py").strip()
        if blob not in old:
            d = os.path.join(HOME, blob)
            os.makedirs(d, exist_ok=True)
            tar = subprocess.run(["git", "-C", REPO, "archive", shas[0] + "^", "scripts"], capture_output=True).stdout
            subprocess.run(["tar", "-x", "-C", d], input=tar, check=True)
            old[blob] = module(os.path.join(d, "scripts"), "gate_" + blob[:10])
        rec["then"] = select(old[blob], files)
    except Exception as e:
        rec["error"] = "%s: %s" % (type(e).__name__, str(e)[:300])
    out.append(rec)
    if len(out) % 50 == 0:
        print(len(out), flush=True)
json.dump(out, open(OUT, "w"))
print("asked %d; today's selector picks Rust tests in %d; the one of the time in %d; errors %d" % (
    len(out), sum(bool(r.get("now")) for r in out), sum(bool(r.get("then")) for r in out), sum("error" in r for r in out)))
