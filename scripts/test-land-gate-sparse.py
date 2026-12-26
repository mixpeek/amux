#!/usr/bin/env python3
"""A lane whose checkout is sparse is weighed and gated on the whole repository. On
2026-12-26 a lane without crates/ and e2e/ had a site change weighed light, and its
gate read rust_not_affected in a tree with no Rust in it, while a machine with the whole
tree picked Rust tests for the same files. Runs the shipped weight and checkout()."""
import os
import stat
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
fails = 0


def check(cond, label):
    global fails
    print(("ok   " if cond else "FAIL ") + label)
    fails += 0 if cond else 1


with tempfile.TemporaryDirectory() as d:
    d = os.path.realpath(d)
    server = os.path.join(d, "server")
    open(server, "w").write("#!/bin/sh\n")
    os.chmod(server, stat.S_IRWXU)
    for k in [k for k in os.environ if k.startswith(("GIT_", "AMUX_"))]:
        del os.environ[k]
    os.environ.update(HOME=d, GIT_CONFIG_GLOBAL=os.devnull, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t",
                      GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t", AMUX_LAND_GATE_PRESSURE="ok",
                      AMUX_LAND_GATE_CI_RUST="off")
    import land_gate as g
    import land_gate_weight as w
    g.LOG = os.path.join(d, "gate.log")
    g.PREBUILT_SERVER = server
    repo, lane = os.path.join(d, "repo"), os.path.join(d, "lane")

    def git(at, *a):
        return subprocess.run(["git", "-C", at, *a], check=True, capture_output=True, text=True).stdout.strip()

    def write(rel, body):
        p = os.path.join(repo, rel)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        open(p, "w").write(body)
    subprocess.run(["git", "init", "-q", "-b", "main", repo], check=True)
    write("crates/srv/Cargo.toml", '[package]\nname = "srv"\n')
    write("crates/srv/tests/site.rs", 'fn t() { read("site/index.html"); }\n')
    write("e2e/a.spec.ts", "\n")
    write("site/index.html", "<p>\n")
    write("docs/a.md", "a\n")
    git(repo, "add", ".")
    git(repo, "commit", "-qm", "base")
    git(repo, "config", "extensions.worktreeConfig", "true")
    git(repo, "worktree", "add", "-q", "--detach", lane)
    git(lane, "sparse-checkout", "set", "--no-cone", "/*", "!/crates/", "!/e2e/")
    check(not os.path.exists(os.path.join(lane, "crates")), "control: the lane's checkout has no crates/")

    for f, want in (("site/index.html", "build"), ("docs/a.md", "light")):
        got = w.weight([f], repo), w.weight([f], lane)
        check(got == (want, want), "%s weighs %s in a whole and in a sparse checkout: %s" % (f, want, got))

    # A gate tree made from the sparse lane, and one an older gate left sparse.
    head = git(lane, "rev-parse", "HEAD")
    old = os.path.join(d, "old")
    git(lane, "worktree", "add", "-q", "--detach", old)
    check(not os.path.exists(os.path.join(old, "crates")), "control: a worktree added from it is sparse too")
    for name, tree in (("a new gate tree", os.path.join(d, "new")), ("a gate tree left sparse by an older gate", old)):
        g.checkout(lane, tree, head)
        there = [p for p in ("crates/srv/Cargo.toml", "e2e/a.spec.ts") if os.path.exists(os.path.join(tree, p))]
        check(len(there) == 2, "%s holds crates/ and e2e/" % name)
        check(len(there) == 2 and "binary(=site)" in g.rust_filter(["site/index.html"], g.crate_pkgs(tree), tree)[0],
              "%s picks the Rust test" % name)
    check(open(g.LOG).read().count("verdict=land_gate_tree_unsparsed") == 2, "each is logged")
    check(not os.path.exists(os.path.join(lane, "crates")) and g.is_sparse(lane), "the lane's own checkout stays sparse")
    git(lane, "sparse-checkout", "set", "--no-cone", "/*", "!/e2e/")
    check(os.path.exists(os.path.join(lane, "crates")), "control: now only e2e/ is left out")
    for name, pick in (("Rust", lambda: g.crate_pkgs(lane)), ("browser", lambda: g.affected(lane, "HEAD"))):
        try:
            pick()
            raised = False
        except RuntimeError:
            raised = True
        check(raised, "picking %s tests in a sparse tree is an error, never 'not affected'" % name)

print("land gate sparse: %d failed" % fails)
sys.exit(1 if fails else 0)
