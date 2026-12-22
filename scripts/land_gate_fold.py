#!/usr/bin/env python3
"""One land gate for several waiting lands of one worker.

`amux land` runs at most two gates at a time on a machine, 30 to 100 minutes
each. On 2026-12-22 nine gates waited, six of them from one worker, some for
five hours. A gate that takes a slot now also tests that worker's other waiting
changes, as one stack on origin/main. The CLI (land_gate_fold_run in `amux`)
claims the waiters; this file decides what may be stacked, builds the stack and
shares the result.

    land_gate_fold.py plan --out FILE [--light] ID TOP [ID TOP...]
        ID names a claimed waiter, TOP its checkout. Run in the holder's
        checkout. Prints, one per line:
          skip ID REASON        this waiter is not in the stack
          take ID SHA           it is, at this commit
          stack SHA SPECS E2E_S the commit to gate, and the scaled e2e budget
    land_gate_fold.py pass FILE   after the stack's gate passed: one receipt per change
    land_gate_fold.py fail FILE   after it failed: each open review finding goes
                                  to the change it is about, so gating that
                                  change alone cannot lose it

What the gate checks is land_gate.py's to say, and it runs whole on the stack.
A change is left out when stacking could make a leg say less than it would say
alone: an [owner] path, a missing `Revert:` trailer, an open blocking review
finding, a merge commit, a stack diff too long for the review to read whole.
"""
import json
import os
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import land_gate as g
import land_review as rv


def replay(repo, onto, commit):
    """`commit` cherry-picked onto `onto` with no checkout: the new commit,
    `onto` itself when it is already there, or None on a conflict. The merge
    base is forced with a throwaway commit, as _land_pick_tree does in `amux`."""
    parent = g.git(repo, "rev-parse", commit + "^").strip()
    syn = g.git(repo, "commit-tree", onto + "^{tree}", "-p", parent, "-m", "amux land fold pick base").strip()
    r = g.sh(["git", "-C", repo, "merge-tree", "--write-tree", syn, commit])
    if r.returncode != 0:
        return None
    tree = r.stdout.split("\n", 1)[0].strip()
    if tree == g.git(repo, "rev-parse", onto + "^{tree}").strip():
        return onto
    who = g.git(repo, "show", "-s", "--format=%an%x00%ae%x00%ad", "--date=raw", commit).rstrip("\n").split("\0")
    env = dict(os.environ, GIT_AUTHOR_NAME=who[0], GIT_AUTHOR_EMAIL=who[1], GIT_AUTHOR_DATE=who[2])
    r = subprocess.run(["git", "-C", repo, "commit-tree", tree, "-p", onto, "-F", "-"], env=env,
                       input=g.git(repo, "show", "-s", "--format=%B", commit), capture_output=True, text=True)
    if r.returncode != 0:
        raise RuntimeError("commit-tree: " + r.stderr.strip()[:300])
    return r.stdout.strip()


def replay_all(repo, onto, commits):
    out = []
    for c in commits:
        new = replay(repo, onto, c)
        if new is None:
            return None, c
        if new != onto:
            out.append(new)
        onto = new
    return onto, out


def member(repo, main, ident, top, tiers, light):
    """The change waiting in checkout `top`, or (None, why it is not stacked)."""
    try:
        head = g.git(top, "rev-parse", "HEAD").strip()
        base = g.git(repo, "merge-base", main, head).strip()
    except (RuntimeError, OSError) as e:
        return None, "unreadable: %s" % str(e)[:160]
    m = {"id": ident, "head": head, "base": base}
    if g.git(repo, "rev-list", "--merges", "%s..%s" % (base, head)).strip():
        return None, "merge_commit"
    m["commits"] = g.git(repo, "rev-list", "--reverse", "%s..%s" % (base, head)).split()
    m["files"] = [f for f in g.git(repo, "diff", "--name-only", base, head).splitlines() if f]
    # Every path a commit touches, so one that adds and one that undoes an
    # [owner] edit is still an [owner] change.
    touched = set(m["files"])
    for c in m["commits"]:
        touched.update(f for f in g.git(repo, "show", "--name-only", "--no-renames", "--format=", c).splitlines() if f)
    if any(g.in_tier(tiers, "owner", f) or f in g.ALWAYS_OWNER for f in touched):
        return None, "owner_gated"
    if g.revert_leg(repo, base, head, tiers)["missing"]:
        return None, "revert_missing"
    if m["commits"]:
        m["key"] = rv.change_key(repo, base, head)
        if any(f.get("status") == "open" and f.get("severity") == "important"
               for f in rv.load_state(m["key"])["findings"].values()):
            return None, "open_review_finding"
    if light and m["files"]:
        import land_gate_weight
        if land_gate_weight.weight(m["files"], repo) != "light":
            return None, "compiles"
    return m, ""


def plan(a):
    repo = g.git(".", "rev-parse", "--show-toplevel").strip()
    g.sh(["git", "-C", repo, "fetch", "-q", "origin", "main"], timeout=300)
    main = g.git(repo, "rev-parse", "origin/main").strip()
    tiers, _ = g.load_tiers(repo)
    waiters = list(zip(a.waiters[::2], a.waiters[1::2]))
    holder, why = member(repo, main, "", repo, tiers, a.light)
    if holder and not holder["commits"]:
        holder, why = None, "already_on_main"
    skipped, members = {}, []
    if holder:
        # An empty first commit names the stack. The review keys its rounds and
        # findings on the first commit's subject, so the stack's never mix with
        # the holder's own, and the reviewer is told what it is reading.
        tip, holder["replayed"] = replay_all(repo, main, holder["commits"])
        if tip is None:
            holder, why = None, "holder_conflicts_with_main"
    if not holder:
        skipped = {i: "holder_" + why for i, _ in waiters}
    else:
        members = [holder]
        for ident, top in waiters:
            m, why = member(repo, main, ident, top, tiers, a.light)
            if m is None:
                skipped[ident] = why
                continue
            new, replayed = replay_all(repo, tip, m["commits"])
            if new is None:
                skipped[ident] = "conflict"
                g.log("verdict=land_gate_fold_conflict lane=%s sibling=%s commit=%s" % (
                    g.lane(), m["head"][:12], replayed[:12]))
                continue
            if len(g.git(repo, "diff", "--stat", "-p", main, new)) > rv.MAX_DIFF_CHARS:
                skipped[ident] = "stack_too_long_to_review"
                continue
            m["replayed"] = replayed
            members.append(m)
            tip = new
    for ident, why in skipped.items():
        print("skip %s %s" % (ident, why))
    if len(members) > 1:
        note = ("land gate fold: %s\n\n%d independent changes of one worker, gated together. Each keeps its own "
                "commits below and lands on its own; review every one of them.\n"
                % (" ".join(m["head"][:12] for m in members), len(members)))
        first = subprocess.run(["git", "-C", repo, "commit-tree", main + "^{tree}", "-p", main, "-F", "-"],
                               input=note, capture_output=True, text=True, check=True).stdout.strip()
        # The same picks again, now on the naming commit.
        tip = first
        for m in members:
            tip, m["replayed"] = replay_all(repo, tip, m["commits"])
        with open(a.file, "w") as f:
            json.dump({"repo": repo, "main": main, "stack": tip, "members": members}, f)
        for m in members[1:]:
            print("take %s %s" % (m["id"], m["head"]))
        # Each change brings the e2e budget it would have had alone.
        print("stack %s %d %d" % (tip, g.MAX_LOCAL_SPECS * len(members), g.E2E_TIMEOUT_S * len(members)))
        g.log("verdict=land_gate_folded changes=%d commits=%d skipped=%d stack=%s heads=%s lane=%s" % (
            len(members), sum(len(m["commits"]) for m in members), len(skipped), tip[:12],
            ",".join(m["head"][:12] for m in members), g.lane()))
    else:
        g.log("verdict=land_gate_fold_none considered=%d reasons=%s lane=%s" % (
            len(waiters), ",".join(sorted(set(skipped.values()))), g.lane()))
    return 0


def share_pass(a):
    p = json.load(open(a.file))
    repo = p["repo"]
    whole = g.patch_id(repo, p["main"], p["stack"])
    try:
        rec = json.load(open(os.path.join(g.receipts_dir(), whole + ".json")))
    except (OSError, ValueError) as e:
        rec = {"why": str(e)}
    if not (whole and rec.get("pass") is True and rec.get("head") == p["stack"]):
        g.log("verdict=land_gate_fold_no_receipt stack=%s lane=%s" % (p["stack"][:12], g.lane()))
        print("land gate fold: the stack's gate left no passing receipt for %s, so nothing is shared" % p["stack"][:12])
        return 1
    for m in p["members"]:
        pid = g.patch_id(repo, m["base"], m["head"])
        if not pid:
            continue
        # Its own commits' patches, and the same commits as they were tested:
        # context lines can differ once a change sits on newer code.
        ids = set(g.commit_patch_ids(repo, m["base"], m["head"]).values())
        for c in m["replayed"]:
            ids.update(g.commit_patch_ids(repo, c + "^", c).values())
        # secs is null: the stack's receipt has the time, once (cicd-audit.py).
        g.write_receipt(dict(rec, patch_id=pid, commit_patch_ids=sorted(ids), head=m["head"], base=m["base"],
                             files=m["files"], secs=None, folded_in=whole))
    g.log("verdict=land_gate_fold_shared changes=%d stack=%s lane=%s" % (len(p["members"]), p["stack"][:12], g.lane()))
    return 0


def share_fail(a):
    p = json.load(open(a.file))
    repo = p["repo"]
    carried = 0
    found = rv.load_state(rv.change_key(repo, p["main"], p["stack"]))["findings"].values()
    for f in found:
        if f.get("status") != "open" or f.get("severity") != "important":
            continue
        for m in p["members"]:
            if f.get("file") not in m["files"]:
                continue
            st = rv.load_state(m["key"])
            if any(rv.same_finding(f, k) for k in st["findings"].values()):
                continue
            fid = "F%d" % (len(st["findings"]) + 1)
            st["findings"][fid] = dict(f, id=fid, carried_from=p["stack"], at=time.time())
            rv.save_state(st)
            carried += 1
    g.log("verdict=land_gate_fold_failed changes=%d findings_carried=%d stack=%s lane=%s" % (
        len(p["members"]), carried, p["stack"][:12], g.lane()))
    return 0


def main():
    import argparse
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("plan")
    s.add_argument("--out", dest="file", required=True)
    s.add_argument("--light", action="store_true")
    s.add_argument("waiters", nargs="+")
    for n in ("pass", "fail"):
        sub.add_parser(n).add_argument("file")
    a = ap.parse_args()
    return {"plan": plan, "pass": share_pass, "fail": share_fail}[a.cmd](a)


if __name__ == "__main__":
    sys.exit(main())
