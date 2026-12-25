#!/usr/bin/env python3
"""A land-review round whose reviewers all timed out reviews nothing, so the next
round still reads the whole change (2026-12-24: round 2 read only what had moved
since a timed-out round 1, and passed a change nobody had reviewed)."""
import os, subprocess, sys, tempfile, glob, json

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

    def claude(_repo, prompt, _schema, _model, _effort="", _info=None):
        asked.append(prompt)
        return ({"summary": "read", "findings": []}, 0.0, None) if up["ok"] else (None, 0.0, "timed out")
    real, lr.claude = lr.claude, claude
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
    # The same patch on a newer main is the same change: main's own commits are
    # not read as this change's, and nothing is asked again.
    git(repo, "checkout", "-q", "--detach", base)
    main2 = commit("peer.py", "someone else's line\n")
    git(repo, "cherry-pick", "%s..%s" % (base, third))
    moved = git(repo, "rev-parse", "HEAD")
    asked.clear()
    r = lr.run(repo, main2, moved, "quick", "k", "m", main2)
    assert (r["verdict"], r["mode"], r["cost_usd"], asked) == ("review_pass", "reused", 0.0, []), r
    # ...and a real edit on top of it is reviewed alone, without the peer's line.
    fourth = commit("d.py", "four, fixed\n")
    r = lr.run(repo, main2, fourth, "quick", "k", "m", main2)
    assert (r["round"], r["mode"]) == (3, "incremental"), r
    assert "someone else" not in asked[0] and "four, fixed" in asked[0] and "(below), in: d.py." in asked[0]
    # Taking a file out of the change is a change to it, so a finding there can close.
    git(repo, "checkout", "-q", "--detach", first)
    git(repo, "rm", "-q", "b.py")
    fifth = commit("c.py", "three\n")
    assert lr.moved_since(repo, base, fifth, second, ["c.py"])[0] == ["b.py"]
    git(repo, "checkout", "-q", "--detach", fourth)
    # A lighter tier's answer does not stand in for a heavier one's.
    asked.clear()
    r = lr.run(repo, main2, fourth, "standard", "k", "m", main2)
    assert r["mode"] != "reused", r
    # Nor does an answer kept before rounds named their tier.
    r = lr.run(repo, base, first, "quick", "old", "m", base)
    kept = max(glob.glob(os.path.join(lr.STATE_DIR, "reviews", "*.json")), key=os.path.getmtime)
    with open(kept) as f:
        st = json.load(f)
    for x in st["rounds"]:
        assert x.pop("tier") == "quick", x
    with open(kept, "w") as f:
        json.dump(st, f)
    r = lr.run(repo, base, first, "deep", "old", "m", base)
    assert r["mode"] != "reused", r

    # One part that never answers: asked twice, then unmeasured.
    # The part that did answer is not asked again.
    seen, dead = [], {"on": True}

    def half(_repo, prompt, _schema, _model, _effort="", _info=None):
        focus = "blast" if "CONTRACTS AND BLAST RADIUS" in prompt else "correct"
        seen.append(focus)
        return (None, 0.0, "ran out of time") if focus == "blast" and dead["on"] else ({"summary": "", "findings": []}, 0.0, None)
    lr.claude = half
    r = lr.run(repo, base, first, "standard", "k2", "m", base)
    assert r["verdict"] == "review_unmeasured" and r["missing_parts"] == 1, r
    assert sorted(seen) == ["blast", "blast", "correct"], seen
    assert "CHANGE IS NOT AT FAULT" in lr.render(r).upper(), lr.render(r)
    seen.clear()
    dead["on"] = False
    r = lr.run(repo, base, first, "standard", "k2", "m", base)
    assert (r["verdict"], r["mode"], seen) == ("review_pass", "full", ["blast"]), (r, seen)

    # A verifier that skips a finding has not refuted it.
    def skips(_repo, prompt, schema, _model, _effort="", _info=None):
        if schema is lr.VOTE_SCHEMA:
            return {"votes": []}, 0.0, None
        return {"summary": "", "findings": [{"file": "b.py", "line": 1, "severity": "important", "title": "bad",
                                             "failure_scenario": "x", "bug_class": "y"}]}, 0.0, None
    lr.claude = skips
    r = lr.run(repo, base, first, "quick", "k3", "m", base)
    assert r["verdict"] == "review_blocking", r

    # The model and effort are always passed, and the receipt says which.
    fake = os.path.join(tmp, "fake")
    with open(fake, "w") as f:
        f.write("#!/bin/sh\necho \"$@\" | tail -1 >> %s\necho '{\"structured_output\": {\"findings\": [], \"summary\": \"\"}}'\n" % (fake + ".log"))
    os.chmod(fake, 0o755)
    os.environ["AMUX_LAND_REVIEW_CLAUDE"] = fake
    lr.claude = real
    for tier in lr.HUNTERS:
        r = lr.run(repo, base, first, tier, "pin-" + tier, "", base)
        assert r["verdict"] == "review_pass" and r["hunter"] == "%s/%s" % lr.HUNT[tier], r
    args = open(fake + ".log").read().splitlines()
    assert len(args) == sum(lr.HUNTERS.values()), args
    for a in args:
        assert "--model claude-" in a and "--effort " in a, a
    # A state saved before this fix: an incremental round built on a timed-out one covers nothing.
    old = [{"head": first, "mode": "full", "measured": False}, {"head": second, "mode": "incremental", "measured": True}]
    assert lr.counted(old) == [], lr.counted(old)
    ran = [{"head": first, "mode": "full", "measured": True}, {"head": second, "mode": "incremental", "measured": True}]
    assert lr.counted(ran) == ran
    assert "verdict=review_round_not_counted key=k rounds=1 counted=0" in open(lr.LOG).read()
    print("ok: a review round that did not run is not counted, and the next reads the whole change; an "
          "unchanged patch is reused; a silent part is asked twice, then unmeasured")


if __name__ == "__main__":
    main()
