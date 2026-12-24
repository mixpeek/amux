#!/usr/bin/env python3
"""A land-review round whose reviewers all timed out reviews nothing, so the next
round still reads the whole change (2026-12-24: round 2 read only what had moved
since a timed-out round 1, and passed a change nobody had reviewed)."""
import os, subprocess, sys, tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import land_review as lr  # noqa: E402


def git(repo, *a):
    return subprocess.run(["git", "-C", repo, *a], check=True, capture_output=True, text=True).stdout.strip()


def main():
    tmp = tempfile.mkdtemp(prefix="lr-rounds-")
    lr.STATE_DIR, lr.LOG = os.path.join(tmp, "state"), os.path.join(tmp, "log")
    repo = os.path.join(tmp, "r")
    os.makedirs(repo)
    git(repo, "init", "-q")
    git(repo, "config", "user.email", "t@example.com")
    git(repo, "config", "user.name", "t")

    def commit(name, text):
        with open(os.path.join(repo, name), "w") as f:
            f.write(text)
        git(repo, "add", "-A")
        git(repo, "commit", "-qm", name)
        return git(repo, "rev-parse", "HEAD")
    base = commit("a.py", "one\n")
    first = commit("b.py", "two\n")
    up, asked = {"ok": False}, []

    def claude(_repo, prompt, _schema, _model):
        asked.append(prompt)
        return ({"summary": "read", "findings": []}, 0.0, None) if up["ok"] else (None, 0.0, "timed out")
    lr.claude = claude
    go = lambda head: lr.run(repo, base, head, "quick", "k", "m", base)
    r = go(first)
    assert (r["verdict"], r["round"], r["mode"]) == ("review_unmeasured", 1, "full"), r
    second = commit("c.py", "three\n")
    up["ok"] = True
    asked.clear()
    r = go(second)
    assert (r["verdict"], r["round"], r["mode"]) == ("review_pass", 1, "full"), "a timed-out round was counted: %s" % r
    assert "review round 2 or 3" not in asked[0], "the change was not read whole"
    # After a round that ran, the next one is incremental, as before.
    third = commit("d.py", "four\n")
    r = go(third)
    assert (r["round"], r["mode"]) == (2, "incremental"), r
    # A state saved before this fix: an incremental round built on a timed-out one covers nothing.
    old = [{"head": first, "mode": "full", "measured": False}, {"head": second, "mode": "incremental", "measured": True}]
    assert lr.counted(old) == [], lr.counted(old)
    ran = [{"head": first, "mode": "full", "measured": True}, {"head": second, "mode": "incremental", "measured": True}]
    assert lr.counted(ran) == ran
    assert "verdict=review_round_not_counted key=k rounds=1 counted=0" in open(lr.LOG).read()
    print("ok: a review round that did not run is not counted, and the next reads the whole change")


if __name__ == "__main__":
    main()
