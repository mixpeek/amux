#!/usr/bin/env python3
"""Does this land's gate compile anything? Prints `light` or `build`.

`amux land` queues the two kinds apart. Measured 2026-12-19: 13 of 43 gates that
waited for a slot compiled nothing (a test, a doc, a script). They waited 20.3 h
in all, 91 min at the median, to run browser tests that took 42 s.

The answer comes from the gate's own rules, imported, so it cannot drift from
them: land_gate.rust_filter picks the Rust tests and land_gate.SERVER_INPUT says
when the e2e server is built. Anything unsure, an error included, is `build`:
a light gate that compiled would be a third compile beside the two allowed.

    land_gate_weight.py [--files F...]   (default: HEAD against origin/main)
"""
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))


def weight(files, repo):
    import land_gate as g
    if not files or not os.access(g.PREBUILT_SERVER, os.X_OK):
        return "build"   # nothing to judge, or no built server for the e2e leg to borrow
    if g.rust_filter(files, g.crate_pkgs(repo))[0]:
        return "build"
    if any(g.SERVER_INPUT.match(f) for f in files):
        return "build"
    return "light"


def main(argv):
    try:
        import land_gate as g
        repo = g.git(".", "rev-parse", "--show-toplevel").strip()
        if argv[:1] == ["--files"]:
            files = argv[1:]
        else:
            base = g.git(repo, "merge-base", os.environ.get("AMUX_LAND_GATE_MAIN", "origin/main"), "HEAD").strip()
            files = [f for f in g.git(repo, "diff", "--name-only", base, "HEAD").splitlines() if f]
        print(weight(files, repo))
    except Exception as e:
        sys.stderr.write("amux land: could not tell whether this gate compiles, so it queues as one that does: "
                         "%s (verdict=land_gate_weight_unmeasured)\n" % e)
        print("build")


if __name__ == "__main__":
    main(sys.argv[1:])
