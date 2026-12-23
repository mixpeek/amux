#!/usr/bin/env python3
"""`amux overlap` finds another lane's unlanded work on the same files, wherever it sits.

The case is 2026-12-22's: a lane worked in a clone of its own under ~/.amux/tmp, so its
commit was in no worktree list and no peer's object store, and two others built the same.
"""
import json
import os
import subprocess
import tempfile
import time
from pathlib import Path

AMUX = Path(__file__).resolve().parents[1] / "amux"


def git(where, *args, lane="t"):
    env = {**os.environ, "GIT_AUTHOR_NAME": lane, "GIT_COMMITTER_NAME": lane, "GIT_AUTHOR_EMAIL": "t@example.invalid", "GIT_COMMITTER_EMAIL": "t@example.invalid"}
    r = subprocess.run(["git", "-c", "core.hooksPath=/dev/null", "-C", str(where), *args], env=env, capture_output=True, text=True)
    assert r.returncode == 0, (args, r.stderr)
    return r.stdout.strip()


def change(where, path, text, message, lane):
    f = Path(where) / path
    f.parent.mkdir(parents=True, exist_ok=True)
    f.write_text(text)
    git(where, "add", path)
    git(where, "commit", "-q", "-m", f"{message}\n\nAmux-Session: {lane}", lane=lane)


with tempfile.TemporaryDirectory(prefix="amux-overlap-") as d:
    root = Path(d).resolve()
    up, mine = root / "up.git", root / "mine"
    git(root, "init", "-q", "--bare", "-b", "main", str(up))
    git(root, "clone", "-q", str(up), str(mine))
    git(mine, "checkout", "-q", "-B", "main")
    change(mine, "registry/services.py", "one\n", "base", "nobody")
    change(mine, "other/file.py", "one\n", "base two", "nobody")
    git(mine, "push", "-q", "origin", "main")
    home = root / "home"
    clone = home / "tmp" / "vision" / "work" / "repo"
    clone.parent.mkdir(parents=True)
    git(root, "clone", "-q", str(up), str(clone))
    tree = root / "tree"
    git(mine, "worktree", "add", "-q", "--detach", str(tree), "origin/main")
    env = {k: v for k, v in os.environ.items() if not k.startswith(("AMUX_", "CC_")) and k not in ("TMUX", "TMUX_PANE")}
    env.update(AMUX_HOME=str(home), CC_HOME=str(home), AMUX_API="https://localhost:1")

    def overlap(*args, cwd=None):
        cwd = cwd or mine
        r = subprocess.run(["bash", str(AMUX), "overlap", *args], cwd=cwd, env=env, capture_output=True, text=True, timeout=60)
        assert r.returncode == 0, (args, r.stdout, r.stderr)
        return r.stdout

    said = overlap("registry")
    assert "No overlap: 2 of 2 checkouts read" in said, said
    assert overlap("--quiet", "registry") == "", "quiet says nothing when nobody overlaps"
    print("PASS control: nobody works on it, and it says how many checkouts it read")

    change(clone, "registry/services.py", "two\n", "registry: private reads", "vision")
    said = overlap("registry/services.py")
    assert "vision: " in said and "registry: private reads" in said and "1 overlap:" in said, said
    assert "No overlap" in overlap("other"), "work on another file is no overlap"
    print("PASS a commit in a lane's own clone is found, on its files alone")

    # Their clone may name the checkout beside it by path, in any case: that is how
    # 2026-12-22's was made, and a first version of this missed it.
    git(clone, "remote", "set-url", "origin", str(root / "Mine"))
    os.rename(mine, root / "Mine")
    mine = root / "Mine"
    git(mine, "worktree", "repair", str(tree))
    said = overlap("registry/services.py", cwd=mine)
    assert "registry: private reads" in said, said
    print("PASS a clone of the checkout itself is found")

    (tree / "other" / "file.py").unlink()
    assert "No overlap" in overlap("other", cwd=mine), "a missing file is no edit"
    git(tree, "checkout", "-q", "--", "other/file.py")
    print("PASS a file a checkout lacks is not somebody's edit")

    sha = git(clone, "rev-parse", "HEAD")
    git(mine, "fetch", "-q", str(clone), sha)
    ticket = home / "locks" / "land-0.q" / "001-1"
    ticket.parent.mkdir(parents=True)
    ticket.write_text(f"vision\n{sha}\n{mine}/.git\n0\n")
    keep = clone.rename(root / "gone")
    said = overlap("registry", cwd=mine)
    assert "in the land queue" in said and "registry: private reads" in said, said
    keep.rename(clone)
    ticket.unlink()
    print("PASS a queued land is found when its checkout is gone")

    (tree / "registry" / "services.py").write_text("draft\n")
    rows = json.loads(overlap("--json", "registry"))["overlaps"]
    assert {r["kind"] for r in rows} == {"commit", "edit"}, rows
    print("PASS uncommitted edits in a worktree are found")

    (mine / "registry" / "services.py").write_text("mine\n")
    said = overlap()
    assert "registry: private reads" in said, said
    print("PASS with no paths it reads what this checkout changed")

    git(clone, "push", "-q", str(up), "HEAD:main")
    git(mine, "fetch", "-q", "origin")
    assert "registry: private reads" not in overlap("registry"), "landed work is no overlap"
    print("PASS landed work drops out")

    # A clone fetches rarely, so its own origin/main is old. What this checkout knows has
    # landed must not count as that lane's work: here 70 such commits, merged into the
    # clone, would fill its answer and push out the one commit that is really unlanded.
    old = root / "home" / "tmp" / "old" / "work" / "repo"
    old.parent.mkdir(parents=True)
    git(root, "clone", "-q", str(up), str(old))
    os.environ["GIT_COMMITTER_DATE"] = "@%d +0000" % (time.time() - 7200)
    change(old, "registry/late.py", "x\n", "registry: the one unlanded", "old")
    del os.environ["GIT_COMMITTER_DATE"]
    git(mine, "checkout", "-q", "-f", "--detach", "origin/main")
    for i in range(70):
        change(mine, "registry/landed.py", f"{i}\n", f"registry: landed {i}", "nobody")
    git(mine, "push", "-q", str(up), "HEAD:main")
    git(mine, "fetch", "-q", str(up), "main:refs/remotes/origin/main")
    git(old, "fetch", "-q", str(up), "main")
    git(old, "merge", "-q", "-m", "merge", "FETCH_HEAD")
    rows = json.loads(overlap("--json", "registry"))["overlaps"]
    subjects = [r["subject"] for r in rows if r["where"] == str(old)]
    assert subjects == ["registry: the one unlanded"], subjects
    print("PASS a clone behind main is judged by what this checkout knows has landed")

    # Worktrees share one object store, so more of them must not cost more git processes:
    # five apiece over 226 checkouts ran the budget out and read none (2026-12-23).
    shim = root / "shim"
    shim.mkdir()
    real = subprocess.run(["bash", "-c", "command -v git"], capture_output=True, text=True).stdout.strip()
    (shim / "git").write_text(f'#!/bin/bash\necho x >> "{root}/calls"\nexec "{real}" "$@"\n')
    (shim / "git").chmod(0o755)

    def calls(*args):
        (root / "calls").write_text("")
        env["PATH"], was = f"{shim}:{env['PATH']}", env["PATH"]
        try:
            said = overlap(*args)
        finally:
            env["PATH"] = was
        return said, (root / "calls").read_text().count("x")

    few = calls("other/nobody.py")[1]
    for i in range(12):
        w = root / f"many{i}"
        git(mine, "worktree", "add", "-q", "--detach", str(w), "origin/main")
    change(root / "many7", "other/nobody.py", "x\n", "other: from a worktree", "seven")
    said, many = calls("other/nobody.py")
    assert "seven: " in said and "other: from a worktree" in said and "many7" in said, said
    assert many <= few + 2, f"12 more worktrees took {many} git processes, up from {few}"
    print(f"PASS 12 more worktrees cost {many - few} more git process(es), and a commit in one is found")

    (clone / ".git" / "HEAD").write_text("garbage\n")
    (clone / ".git" / "index").touch()
    said = json.loads(overlap("--json", "registry"))
    assert str(clone) in [u["where"] for u in said["unread"]], said
    assert "NOT read" in overlap("registry"), "the plain answer says so too"
    print("PASS an unreadable checkout is not reported as clean")
