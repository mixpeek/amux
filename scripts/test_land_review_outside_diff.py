#!/usr/bin/env python3
"""AF-1798: a land-review finding in code the change did not touch cannot block.

Builds a throwaway repo, changes lines 50-52 of a 100-line file, and runs
land_review's own demotion over findings on, near and far from that hunk."""
import os, subprocess, sys, tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import land_review as lr  # noqa: E402


def git(repo, *a):
    return subprocess.run(["git", "-C", repo, *a], check=True, capture_output=True, text=True).stdout.strip()


def main():
    repo = tempfile.mkdtemp(prefix="lr-outside-diff-")
    git(repo, "init", "-q")
    git(repo, "config", "user.email", "t@example.com")
    git(repo, "config", "user.name", "t")
    lines = ["line %d" % i for i in range(1, 101)]
    with open(os.path.join(repo, "app.js"), "w") as f:
        f.write("\n".join(lines) + "\n")
    with open(os.path.join(repo, "other.js"), "w") as f:
        f.write("untouched\n")
    git(repo, "add", "-A")
    git(repo, "commit", "-qm", "base")
    base = git(repo, "rev-parse", "HEAD")
    lines[49:52] = ["changed 50", "changed 51", "changed 52"]
    del lines[79]  # a pure deletion at old line 80
    with open(os.path.join(repo, "app.js"), "w") as f:
        f.write("\n".join(lines) + "\n")
    git(repo, "commit", "-qam", "change")
    head = git(repo, "rev-parse", "HEAD")

    ranges = lr.changed_ranges(repo, base, head)
    assert set(ranges) == {"app.js"}, ranges
    cands = [
        {"file": "app.js", "line": 51, "severity": "important"},    # on the hunk
        {"file": "app.js", "line": 56, "severity": "important"},    # 4 lines below it
        {"file": "app.js", "line": 79, "severity": "important"},    # where the deletion was
        {"file": "app.js", "line": 30, "severity": "important"},    # old code, same file
        {"file": "other.js", "line": 1, "severity": "important"},   # a file the change never touched
        {"file": "app.js", "line": 30, "severity": "nit"},          # not important: left alone
        {"file": "app.js", "line": "?", "severity": "important"},   # no usable line: reviewer stands
        {"file": "app.js", "severity": "important"},                # no line at all: reviewer stands
    ]
    n = lr.demote_outside_diff(ranges, cands)
    sev = [c["severity"] for c in cands]
    want = ["important", "important", "important", "pre-existing", "pre-existing", "nit", "important", "important"]
    assert sev == want, sev
    assert n == 2, n
    assert all(c.get("demoted") == "outside_diff" for c in cands if c["severity"] == "pre-existing"), cands
    # A diff that cannot be read demotes nothing (fail closed).
    bad = lr.changed_ranges(repo, base, "0" * 40)
    assert bad is None, bad
    keep = [{"file": "other.js", "line": 1, "severity": "important"}]
    assert lr.demote_outside_diff(bad, keep) == 0 and keep[0]["severity"] == "important", keep
    print("ok: land review demotes findings outside the diff (%d of %d), and nothing when the diff is unreadable" % (n, len(cands)))


if __name__ == "__main__":
    main()
