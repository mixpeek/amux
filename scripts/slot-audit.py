"""Scratch: for each `id sha sha ...` line, does the change select browser tests, asked on the whole
tree of each of its commits: of that tree's own scripts/ci-affected.mjs, then of today's."""
import json
import os
import subprocess
import sys

REPO, LIST, OUT = sys.argv[1:4]
TREE = REPO + "-tree"


def run(a, cwd=REPO):
    return subprocess.run(a, cwd=cwd, capture_output=True, text=True, errors="replace")


def git(*a, cwd=REPO):
    r = run(["git", *a], cwd)
    if r.returncode:
        raise RuntimeError(r.stderr[-200:])
    return r.stdout


def ask(sha):
    r = run(["node", "scripts/ci-affected.mjs", "--event", "pull_request", "--base", sha + "^", "--head", sha], TREE)
    try:
        e = json.loads(r.stdout).get("e2e") or {}
    except ValueError:
        raise RuntimeError("no verdict: " + (r.stderr or r.stdout)[:500])
    return {"run": bool(e.get("run")), "full": bool(e.get("full")), "specs": list(e.get("specs") or [])[:60]}


git("worktree", "add", "-q", "-f", "--detach", TREE, "HEAD")
n = run(["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"])
print("npm", n.returncode, n.stderr[-200:])
os.symlink(os.path.join(REPO, "node_modules"), os.path.join(TREE, "node_modules"))
today = git("rev-parse", "HEAD").strip()
os.environ.pop("GITHUB_OUTPUT", None)
out = []
for line in open(LIST):
    i, *shas = line.split()
    rec = {"id": int(i), "then": {}, "now": {}, "errors": []}
    for s in shas:
        git("checkout", "-q", "-f", "--detach", s, cwd=TREE)
        for which in ("then", "now"):
            try:
                if which == "now":
                    git("checkout", "-q", today, "--", "scripts", cwd=TREE)
                rec[which][s] = ask(s)
            except Exception as e:
                rec["errors"].append("%s %s %s" % (which, s[:9], str(e)[:500]))
        git("reset", "-q", "--hard", s, cwd=TREE)
    rec["files"] = {s: git("diff-tree", "--no-commit-id", "--name-only", "-r", s).split("\n")[:12] for s in shas}
    out.append(rec)
json.dump(out, open(OUT, "w"))
print("asked %d; then %d; now %d; with errors %d" % (len(out), sum(any(v["run"] for v in r["then"].values()) for r in out),
      sum(any(v["run"] for v in r["now"].values()) for r in out), sum(bool(r["errors"]) for r in out)))
