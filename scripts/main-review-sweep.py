#!/usr/bin/env python3
"""Reviews every commit on main that reached it with no review.

Owner, 2026-12-22: "Make sure we review every commit ... to ensure it is not
getting in the models way". The review runs before main, in `amux land`
(scripts/land_review.py against REVIEW.md), where it can still stop a change.
Measured that day: 88 of the week's 477 commits had no passing gate with a
review behind them (a direct push, a skipped gate, another machine). This sweep
finds those and runs the SAME review on each, so there is one rubric.

    python3 scripts/main-review-sweep.py [--repo DIR] [--ref origin/main] [--dry-run]

- A commit counts as reviewed when a land receipt holding its patch-id has a
  review leg that ran, whatever the other legs said. The patch-id survives the
  rebase a land does.
- A model runs only for a commit nobody reviewed. No such commit, no model call.
- A blocking finding goes once to the worker that wrote the commit (its
  Amux-Session trailer). A commit whose session gave no worker name, or a
  worker that cannot be reached, goes to AMUX_REVIEW_SWEEP_FALLBACK when set.
  Nothing is reverted and nothing goes to the owner.
- At most AMUX_REVIEW_SWEEP_MAX (6) commits a run, oldest first; the rest are
  counted as `deferred` and taken by the next run. A review that could not run
  is tried again, three times in all, then counted as `gave_up`. The try is
  written down before the review starts, so one that is killed counts too: on
  2026-12-22 a scheduler limit killed the same review each run, and the 15
  commits behind it would have waited for good.
- One sweep at a time: a second one says verdict=review_sweep_busy and stops.

Prints and logs one line: verdict=review_sweep_clean | review_sweep_findings |
review_sweep_unmeasured, with the counts it is over. Exit 1 only when it could
not measure.
"""
import argparse
import fcntl
import json
import os
import re
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
HOME = os.environ.get("AMUX_HOME") or os.path.expanduser("~/.amux")
GATE = os.path.expanduser(os.environ.get("AMUX_LAND_GATE_HOME") or os.path.join(HOME, "land-gate"))   # as land_review.py
RECEIPTS = os.path.join(GATE, "receipts")
STATE = os.path.join(GATE, "review-sweep.json")
LOG = os.path.join(HOME, "logs", "review-sweep.log")
RAN = ("review_pass", "review_blocking", "review_capped")
FIRST_RUN_S = 24 * 3600
TRIES = 3
KEEP_S = 14 * 24 * 3600


def git(repo, *a, stdin=None):
    r = subprocess.run(["git", "-C", repo, *a], input=stdin, capture_output=True, text=True, errors="replace")
    if r.returncode != 0:
        raise RuntimeError("git %s: %s" % (" ".join(a[:3]), r.stderr.strip()[-300:]))
    return r.stdout


def reviewed_patch_ids():
    """(patch-ids whose review ran, receipts read, receipts unreadable)."""
    out, read, bad = set(), 0, 0
    for name in os.listdir(RECEIPTS) if os.path.isdir(RECEIPTS) else []:
        if not name.endswith(".json"):
            continue
        try:
            with open(os.path.join(RECEIPTS, name)) as f:
                d = json.load(f)
        except (OSError, ValueError):
            bad += 1
            continue
        read += 1
        if ((d.get("legs") or {}).get("review") or {}).get("verdict") in RAN:
            out.update(d.get("commit_patch_ids") or [])
            out.add(d.get("patch_id"))
    return out, read, bad


def patch_id(repo, sha):
    p = git(repo, "patch-id", "--stable", stdin=git(repo, "show", sha)).split()
    return p[0] if p else None


def load_state():
    try:
        with open(STATE) as f:
            return json.load(f)
    except FileNotFoundError:
        return {}


def save_state(st):
    os.makedirs(os.path.dirname(STATE), exist_ok=True)
    tmp = "%s.tmp.%d" % (STATE, os.getpid())
    with open(tmp, "w") as f:
        json.dump(st, f, indent=1)
    os.replace(tmp, STATE)


def review(repo, sha):
    r = subprocess.run([sys.executable, os.path.join(HERE, "land_review.py"), "--repo", repo,
                        "--base", sha + "^", "--head", sha, "--key", "main:" + sha, "--json"],
                       capture_output=True, text=True)
    try:
        return json.loads(r.stdout)
    except ValueError:
        return {"verdict": "review_unmeasured", "errors": [(r.stderr or r.stdout)[-300:]]}


def tell(lane, sha, subject, found, whose="Your commit"):
    text = ("Ask: fix these in a follow-up commit, or answer why they are fine. %s %s (%s) is on main and "
            "no review had run on it, so the sweep reviewed it against REVIEW.md:\n\n%s"
            % (whose, sha[:9], subject, "\n\n".join("- %s:%s %s\n  %s" % (
                f.get("file"), f.get("line"), f.get("title"), f.get("failure_scenario")) for f in found)))
    cmd = (os.environ.get("AMUX_REVIEW_SWEEP_SEND") or "amux send").split()
    r = subprocess.run(cmd + [lane, "--stdin"], input=text, capture_output=True, text=True)
    return r.returncode == 0


def deliver(lane, sha, subject, found):
    """Where the finding went: the author's lane, the fallback lane, or ''."""
    named = lane if re.fullmatch(r"[A-Za-z0-9][\w.-]*", lane) else ""
    if named and tell(named, sha, subject, found):
        return named
    spare = os.environ.get("AMUX_REVIEW_SWEEP_FALLBACK", "").strip()
    if spare and spare != named and tell(spare, sha, subject, found, "No worker could be told about this one. Commit"):
        return spare
    return ""


def say(line):
    line = "%s %s" % (time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), line)
    print(line)
    os.makedirs(os.path.dirname(LOG), exist_ok=True)
    with open(LOG, "a") as f:
        f.write(line + "\n")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--repo", default=os.path.dirname(HERE))
    ap.add_argument("--ref", default="origin/main")
    ap.add_argument("--dry-run", action="store_true")
    a = ap.parse_args()
    most = int(os.environ.get("AMUX_REVIEW_SWEEP_MAX", "6"))
    os.makedirs(GATE, exist_ok=True)
    lock = open(STATE + ".lock", "w")   # held until this process ends, however it ends
    if not a.dry_run:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            say("verdict=review_sweep_busy measured=false why=\"another sweep is running\"")
            return 0
    try:
        st = load_state()
        since = st.get("since") or int(time.time()) - FIRST_RUN_S
        done = st.setdefault("done", {})
        tries = st.setdefault("tries", {})
        shas = git(a.repo, "log", "--reverse", "--no-merges", "--since=%d" % since, "--format=%H", a.ref).split()
        have, read, bad = reviewed_patch_ids()
        todo = [s for s in shas if s not in done and patch_id(a.repo, s) not in have]
    except (OSError, ValueError, RuntimeError) as e:
        say("verdict=review_sweep_unmeasured measured=false why=%s" % json.dumps(str(e)[:300]))
        return 1
    found = told = untold = unmeasured = gave_up = 0
    if not a.dry_run:
        for sha in [s for s in todo if tries.get(s, 0) >= TRIES]:   # killed on its last try
            done[sha] = ["gave_up", int(time.time())]
            gave_up += 1
            say("commit=%s verdict=review_sweep_gave_up tries=%d" % (sha[:9], tries.pop(sha)))
        todo = [s for s in todo if s not in done]
    take = todo[:most]
    for sha in [] if a.dry_run else take:
        tries[sha] = tries.get(sha, 0) + 1
        save_state(st)
        out = review(a.repo, sha)
        subject = git(a.repo, "log", "-1", "--format=%s", sha).strip()
        if out.get("verdict") == "review_unmeasured":
            unmeasured += 1
            say("commit=%s verdict=review_sweep_commit_unmeasured try=%d why=%s"
                % (sha[:9], tries[sha], json.dumps(str(out.get("errors"))[:200])))
            if tries[sha] >= TRIES:
                gave_up += 1
                done[sha] = ["gave_up", int(time.time())]
                tries.pop(sha)
        else:
            hits = out.get("blocking") or []
            done[sha] = [out["verdict"], int(time.time())]
            tries.pop(sha, None)
            lane = (re.findall(r"^Amux-Session:\s*(\S+)", git(a.repo, "log", "-1", "--format=%B", sha), re.M) or [""])[-1]
            to = "-"
            if hits:
                found += 1
                to = deliver(lane, sha, subject, hits)
                told, untold = told + bool(to), untold + (not to)
            say("commit=%s lane=%s verdict=%s blocking=%d told=%s" % (sha[:9], lane or "unknown", out["verdict"], len(hits), to or "nobody"))
        save_state(st)
    # The window closes only behind commits that are settled, so a deferred or
    # failed one is looked at again next time.
    if not a.dry_run:
        left = [s for s in todo if s not in done]
        st["since"] = int(git(a.repo, "log", "-1", "--format=%ct", left[0])) - 1 if left else int(time.time()) - 3600
        # Kept by age, not by the window: the window moves back an hour after a
        # quiet run, and a commit dropped here would be reviewed twice.
        st["done"] = {k: v for k, v in done.items() if v[1] > time.time() - KEEP_S}
        save_state(st)
    verdict = "review_sweep_findings" if found else "review_sweep_unmeasured" if take and unmeasured == len(take) else "review_sweep_clean"
    say("verdict=%s measured=%s n_considered=%d already_reviewed=%d reviewed_now=%d with_findings=%d told=%d untold=%d "
        "unmeasured=%d gave_up=%d deferred=%d receipts=%d receipts_unreadable=%d dry_run=%s"
        % (verdict, str(verdict != "review_sweep_unmeasured").lower(), len(shas), len(shas) - len(todo),
           0 if a.dry_run else len(take) - unmeasured, found, told, untold, unmeasured, gave_up,
           len(todo) - len(take), read, bad, str(a.dry_run).lower()))
    return 1 if verdict == "review_sweep_unmeasured" else 0


if __name__ == "__main__":
    sys.exit(main())
