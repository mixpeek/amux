#!/usr/bin/env python3
"""Does this land's gate compile anything? Prints `light` or `build`.

`amux land` queues the two kinds apart. Measured 2026-12-19: 13 of 43 gates that
waited for a slot compiled nothing (a test, a doc, a script). They waited 20.3 h
in all, 91 min at the median, to run browser tests that took 42 s.

The answer comes from the gate's own rules, imported, so it cannot drift from
them: land_gate.rust_filter picks the Rust tests and land_gate.SERVER_INPUT says
when the e2e server is built. Anything unsure, an error included, is `build`:
a light gate that compiled would be a third compile beside the two allowed.

`ci` (2026-12-23, docs/design/set-and-forget-landing.md): a gate that would
compile, on a host at pressure=critical with the CI handoff on (or at any
pressure with AMUX_LAND_GATE_CI_RUST=always), compiles nothing here. Its Rust leg and its e2e server's tests are decided by CI on the
composed commit, so it waits in its own line (AMUX_LAND_GATE_CI_SLOTS) instead
of behind the two compile slots. 27 gates stood in that line at 14:35 that day.

`refused` (2026-12-23): a commit that needs a `Revert:` trailer has none. The
gate refuses that whatever the tests say, in a second, and one land waited
38 min in line to hear it. `amux land` stops before the line on this word; an
older one queues as before and the gate itself refuses.

    land_gate_weight.py [--files F...]   (default: HEAD against origin/main)
"""
import os
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))


def weight(files, repo, pressure=None, owner=None):
    """light, ci or build. `owner` is the gate's owner leg for these files: an approved change to the gate goes
    to a runner like any other. Left out here, it waited in the build line for GitHub's whole rust run while
    the gate itself would have used the pool (two lands, 2026-12-26)."""
    w = _weight(files, repo)
    if w != "build":
        return w
    import land_gate as g
    # AMUX_LAND_GATE_PRESSURE pins the reading (tests).
    level = pressure() if pressure else (os.environ.get("AMUX_LAND_GATE_PRESSURE") or g.memory_level())
    g.owner_tier_mode(repo, files, owner=owner)
    why = g.ci_rust_reason({"pressure": level}, None)
    if why:
        sys.stderr.write("amux land: this gate's Rust and e2e server tests run on CI and it compiles nothing here "
                         "(verdict=land_gate_weight_ci reason=%s pressure=%s)\n" % (why, level))
        return "ci"
    # Said aloud, with the owner leg's answer: an approved change sent here is the fault of 2026-12-26 again.
    sys.stderr.write("amux land: this gate compiles here, in the build line (verdict=land_gate_weight_build owner=%s "
                     "mode=%s pressure=%s)\n" % ((owner or {}).get("verdict") or "none", g.CI_RUST_MODE, level))
    return "build"


def _weight(files, repo):
    import land_gate as g
    if not files or not os.access(g.PREBUILT_SERVER, os.X_OK):
        return "build"   # nothing to judge, or no built server for the e2e leg to borrow
    if g.is_sparse(repo):
        return _weight_sparse(g, files, repo)
    pkgs = g.crate_pkgs(repo)
    if not pkgs and any(f.startswith("crates/") for f in files):
        return "build"   # no crate list to judge a crate's files by
    # With the tree, as the gate asks it: without one, a script that a Rust test
    # reads looked free, and its gate held the light slot 51 min in the build
    # line on 2026-12-24 with every light land behind it.
    if g.rust_filter(files, pkgs, repo)[0]:
        return "build"
    if any(g.SERVER_INPUT.match(f) for f in files):
        return "build"
    return "light"


def _weight_sparse(g, files, repo):
    """The weight where the checkout leaves files out. It may hold no crates/, and then no Rust test
    reads anything: on 2026-12-26 a site change was weighed light, and GitHub's machine, with the whole
    tree, picked Rust tests for it. One search of the committed Rust sources (7 to 9 s on this Mac at
    load 80; writing them out took 186): rust_filter picks a test for a file outside crates/ only when
    a source names it, so a name found nowhere is light. A name found is `build`, which may be too much."""
    if any(f.startswith("crates/") or g.SERVER_INPUT.match(f) for f in files):
        return "build"
    names = sorted({os.path.basename(f) for f in files if not f.endswith(".rs")})
    if not names:
        return "light"
    if len(names) > 500:
        return "build"
    r = subprocess.run(["git", "-C", repo, "grep", "-q", "-F", *[a for n in names for a in ("-e", n)], "HEAD", "--",
                        "crates/**/*.rs"], capture_output=True, text=True, timeout=300)
    if r.returncode > 1:
        raise RuntimeError("git grep: " + r.stderr.strip()[-200:])
    return "light" if r.returncode else "build"


def main(argv):
    try:
        import land_gate as g
        if argv[:1] == ["--files"]:
            # Also outside a git checkout: the push hook runs tests in a `git archive` copy.
            top = subprocess.run(["git", "rev-parse", "--show-toplevel"], capture_output=True, text=True)
            owner = None
            repo = top.stdout.strip() if top.returncode == 0 else os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
            files = argv[1:]
        else:
            repo = g.git(".", "rev-parse", "--show-toplevel").strip()
            base = g.git(repo, "merge-base", os.environ.get("AMUX_LAND_GATE_MAIN", "origin/main"), "HEAD").strip()
            missing = g.revert_leg(repo, base, "HEAD", g.load_tiers(repo)[0])["missing"]
            for m in missing:
                sys.stderr.write("  %s %s touches %s and has no `Revert: <how to undo it>` trailer\n" % (
                    m["commit"], m["subject"], ", ".join(m["files"])))
            if missing:
                sys.stderr.write("amux land: refused before the line, as the gate would refuse it after "
                                 "(verdict=land_gate_refused_early reason=revert_missing)\n")
                print("refused")
                return
            files = [f for f in g.git(repo, "diff", "--name-only", base, "HEAD").splitlines() if f]
            owner = g.owner_leg(repo, base, "HEAD", g.load_tiers(repo)[0], request=False)   # asks nobody: the gate files the ask
        print(weight(files, repo, owner=owner))
    except Exception as e:
        sys.stderr.write("amux land: could not tell whether this gate compiles, so it queues as one that does: "
                         "%s (verdict=land_gate_weight_unmeasured)\n" % e)
        print("build")


if __name__ == "__main__":
    main(sys.argv[1:])
