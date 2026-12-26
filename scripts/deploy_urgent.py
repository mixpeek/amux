#!/usr/bin/env python3
"""Must this deploy go out now, although the last restart was recent?

    deploy_urgent.py <repo> <last deployed commit> <commit to deploy> [<file naming main's last red tip>]

Prints the reason, or nothing. Asked by rust-auto-build.sh only while it would hold a deploy to
batch it with the next ones. Three things are urgent in what the deploy would add:
  - a revert, by its subject or git's own "This reverts commit" line (the `Revert:` trailer every
    commit here carries says how to undo it, and is no revert);
  - a commit that turns main green: its last red tip is in here;
  - a change the owner's release priorities say goes First (release_priority.py, confirmed by the
    server, so a line in a file on this Mac is not enough).
Anything unreadable is not urgent, and says so on stderr: the hold is minutes, never a refusal.
"""
import os
import re
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
REVERT = re.compile(r'^revert(?:\([^)]*\))?!?[: ]', re.I)
BODY = re.compile(r"^This reverts commit [0-9a-f]{7,40}", re.M)


def git(repo, *a):
    return subprocess.run(["git", "-C", repo, *a], capture_output=True, text=True, timeout=30)


def reason(repo, last, head, red="", first=None):
    rng = "%s..%s" % (last, head)
    r = git(repo, "log", "--max-count=200", "--format=%h%x1f%s%x1f%b%x1e", rng, "--")
    if r.returncode:
        print("deploy_urgent: %s could not be read, so nothing is urgent (verdict=deploy_urgent_unread)" % rng, file=sys.stderr)
        return ""
    for c in filter(None, (x.strip() for x in r.stdout.split("\x1e"))):
        sha, subject, body = (c.split("\x1f") + ["", ""])[:3]
        if REVERT.match(subject) or BODY.search(body):
            return "%s is a revert" % sha
    inside = lambda c, of: git(repo, "merge-base", "--is-ancestor", c, of).returncode == 0
    if red and inside(red, head) and not inside(red, last):
        return "main was red at %s and this turns it green" % red[:9]
    key = (first or set_first)(repo, rng)
    return "%s is set to First" % key if key else ""


def set_first(repo, rng):
    import release_priority as rp
    every = rp.read()
    keys = rp.keys_of(repo, rng, every) if every else []
    mine = rp.confirmed({k: v for k, v in every.items() if k in keys and v["state"] == "first"}, rp.ask_server)
    return next(iter(mine), "")


if __name__ == "__main__":
    red = ""
    if len(sys.argv) > 4 and os.path.isfile(sys.argv[4]):
        red = open(sys.argv[4]).read().strip()
    try:
        print(reason(sys.argv[1], sys.argv[2], sys.argv[3], red if re.fullmatch("[0-9a-f]{40}", red) else ""), end="")
    except Exception as e:
        print("deploy_urgent: %s: %s (verdict=deploy_urgent_unread)" % (type(e).__name__, e), file=sys.stderr)
