#!/usr/bin/env python3
"""Disk RCA 20261214-051204: the shared git guard refuses a full `git worktree
add` in a repository that ships scripts/worktree.sh (the sparse helper), and
leaves every other worktree add alone."""
import json
import os
import subprocess
import sys
import tempfile

HOOK = os.path.join(os.path.dirname(os.path.abspath(__file__)), "git-shared-guard.py")


def run(command, cwd, home):
    env = dict(os.environ, AMUX_HOME=home, AMUX_SESSION="")
    p = subprocess.run([sys.executable, HOOK],
                       input=json.dumps({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": cwd}),
                       capture_output=True, text=True, env=env, timeout=30)
    return "worktree.sh add" in p.stdout


def repo(path, helper):
    os.makedirs(path)
    subprocess.run(["git", "init", "-q", path], check=True)
    if helper:
        os.makedirs(os.path.join(path, "scripts"))
        open(os.path.join(path, "scripts", "worktree.sh"), "w").write("#!/bin/sh\n")


def main():
    fails = []
    with tempfile.TemporaryDirectory() as t:
        sparse, plain, home = os.path.join(t, "mono"), os.path.join(t, "plain"), os.path.join(t, "home")
        repo(sparse, True)
        repo(plain, False)

        def check(name, got, want):
            if got != want:
                fails.append(f"{name}: refused={got}, expected {want}")

        check("full add in the helper's repo", run("git worktree add --detach ../x origin/main", sparse, home), True)
        check("full add via -C", run(f"git -C {sparse} worktree add ../x origin/main", plain, home), True)
        check("full add via quoted -C", run(f"git -C '{sparse}' worktree add -b f ../x", plain, home), True)
        check("--no-checkout passes", run("git worktree add --no-checkout --detach ../x origin/main", sparse, home), False)
        check("AMUX_FULL_WORKTREE=1 passes", run("AMUX_FULL_WORKTREE=1 git worktree add ../x", sparse, home), False)
        check("a repo with no helper passes", run("git worktree add ../x", plain, home), False)
        check("-C into a repo with no helper", run(f"git -C {plain} worktree add ../x", sparse, home), False)
        check("worktree list passes", run("git worktree list", sparse, home), False)
        check("words in a string pass", run("echo 'git worktree add ../x'", sparse, home), False)
        check("the helper itself passes", run(f"{sparse}/scripts/worktree.sh add ../x", sparse, home), False)
        log = os.path.join(home, "logs", "tool-corrections.jsonl")
        events = [json.loads(l)["event"] for l in open(log)] if os.path.exists(log) else []
        if events.count("full_worktree_refused") != 3:
            fails.append(f"expected 3 full_worktree_refused log lines, got {events}")
    if fails:
        print("FAIL\n  " + "\n  ".join(fails))
        return 1
    print("ok: full worktree guard, 10 cases and the log signal")
    return 0


if __name__ == "__main__":
    sys.exit(main())
