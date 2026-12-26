#!/usr/bin/env python3
"""The land gate's checks leg (AF-1821): the repo-wide catalogue checks no
changed path points to run when the change touches what they guard, a failure
blocks unless origin/main fails it too, and a catalogue step the leg names but
checks.yml lacks is a failure, not a skip. On 2026-12-11 and 12-12 a header
change (a3e4dbcfa) and an unwired test (6679c1a66) passed the gate and held
main's checks red for hours."""
import os
import shutil
import sys
import tempfile

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(HERE, "scripts"))
import land_gate as g  # noqa: E402

fails = 0


def check(cond, label):
    global fails
    print(("ok   " if cond else "FAIL ") + label)
    if not cond:
        fails += 1


SITE, WIRED, GUARD, CAT, LINT, VERBS, HOSTED, PICKS, KEY = (n for n, _ in g.CHECKS_LEG)


def names(files, added=()):
    return [n for n, _ in g.checks_selected(files, set(added))]


# Selection: each check runs only when the change touches what it guards.
check(names(["site/blog/x/index.html"]) == [SITE], "a site page selects the header check")
check(names(["scripts/site-header.html"]) == [SITE], "the header template selects it")
check(names(["scripts/test-new.py"], ["scripts/test-new.py"]) == [WIRED, GUARD], "a new scripts/test-* selects both harness checks")
check(names(["scripts/test-old.sh"]) == [], "an edited existing test selects neither")
check(names([".github/workflows/checks.yml"]) == [CAT, HOSTED], "a workflow change selects the catalogue check and the self-hosted guard")
check(names(["scripts/ci-self-hosted-guard.py"]) == [HOSTED], "so does the guard itself, for its own check")
check(names(["scripts/ci-affected.mjs"]) == [PICKS], "the affected-test selector selects its own check")
new_test = "crates/amux-server/tests/new_walk.rs"
check(names([new_test], [new_test]) == [PICKS, KEY], "a new Rust test file selects it: the selector lists the tests that walk the tree")
check(names([new_test]) == [KEY], "an edited one selects only the cache-key check, as any Rust file does")
check(names(["amux"]) == [LINT, VERBS], "the CLI at the root selects its shellcheck and its verbs check")
check(names(["crates/amux-server/src/api/board.rs"]) == [KEY], "a Rust change selects the cache-key check alone")
check(g.checks_leg("/nonexistent", ["docs/x.md"], set(), lambda: "/nonexistent")["verdict"] == "checks_none",
      "nothing selected reads checks_none, measured")


def tree(steps):
    """A throwaway repo root with the real ci-checks.py and a catalogue of `steps`."""
    t = tempfile.mkdtemp(prefix="checks-leg-")
    os.makedirs(os.path.join(t, "scripts"))
    os.makedirs(os.path.join(t, ".github", "workflows"))
    shutil.copy(os.path.join(HERE, "scripts", "ci-checks.py"), os.path.join(t, "scripts", "ci-checks.py"))
    with open(os.path.join(t, ".github", "workflows", "checks.yml"), "w") as f:
        f.write("jobs:\n  catalogue:\n    if: false\n    steps:\n")
        for name, run in steps:
            f.write("      - name: %s\n        run: %s\n" % (repr(name), repr(run)))
    return t


site = ["site/a.html"]
ok_tree = tree([(SITE, "true")])
r = g.checks_leg(ok_tree, site, set(), lambda: ok_tree)
check(r["verdict"] == "checks_pass" and r["ran"][0]["selected_by"] == "site/a.html", "a passing check passes and names what selected it")

bad, good = tree([(SITE, "echo drift on 445 pages; false")]), tree([(SITE, "true")])
r = g.checks_leg(bad, site, set(), lambda: good)
check(r["verdict"] == "checks_fail" and r["failing"] == [SITE] and "drift" in r["details"][SITE],
      "a check this change breaks blocks, with its output")
check("FAIL      " + SITE in g.render({"owner": {"verdict": "owner_not_needed"}, "revert": {"verdict": "revert_ok"},
                                       "rust": {"verdict": "rust_skipped"}, "e2e": {"verdict": "e2e_skipped"},
                                       "checks": r, "review": {"verdict": "review_skipped"}}),
      "the render names the failing check")

bad_base = tree([(SITE, "false")])
r = g.checks_leg(bad, site, set(), lambda: bad_base)
check(r["verdict"] == "checks_pass" and r["inherited"] == [SITE], "a check origin/main also fails is inherited and does not block")

# Main being red for one thing excuses that thing only. A shape per check that reddened main.
for label, was, now, new in (
        ("a second unguarded harness", "  FAIL  every harness\\n  1 of 150:\\n    scripts/test-old.sh", "  FAIL  every harness\\n  2 of 151:\\n    scripts/test-new.sh\\n    scripts/test-old.sh", "scripts/test-new.sh"),
        ("another shellcheck finding of a kind main has", "In amux line 9:\\n  ^-^ SC2178 (warning): string.", "In amux line 12:\\n  ^-^ SC2178 (warning): string.\\nIn amux line 40:\\n     ^--^ SC2178 (warning): string.", "SC2178 (warning): string."),
        ("another failed cell", "  FAIL  a is b", "  FAIL  a is b\\n  FAIL  c is d", "FAIL c is d")):
    here, main_ = (tree([(SITE, "printf '%s\\n' && false" % t)]) for t in (now, was))
    r = g.checks_leg(here, site, set(), lambda: main_)
    check(r["verdict"] == "checks_fail" and new in r["details"][SITE].split("not for:")[-1].split("\n  ", 1)[-1], label + " blocks though main fails the check")
    r = g.checks_leg(main_, site, set(), lambda: here)
    check(r["inherited"] == [SITE], "control: " + label + " that only main has does not")
    shutil.rmtree(here); shutil.rmtree(main_)

renamed = tree([("site header, renamed", "true")])
r = g.checks_leg(renamed, site, set(), lambda: renamed)
check(r["verdict"] == "checks_fail" and "no catalogue step" in r["details"][SITE],
      "a step the leg names but checks.yml lacks fails by name")

check(g.checks_leg("/nonexistent", site, set(), lambda: "/nonexistent")["verdict"] == "checks_unmeasured",
      "an unreadable catalogue is unmeasured")

for t in (ok_tree, bad, good, bad_base, renamed):
    shutil.rmtree(t, ignore_errors=True)
print("%d failed" % fails)
sys.exit(1 if fails else 0)
