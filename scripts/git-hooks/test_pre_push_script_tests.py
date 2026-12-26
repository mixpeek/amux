#!/usr/bin/env python3
"""The pre-push script-tests leg (AF-1073).

land_gate.py runs Rust tests and e2e specs and no scripts/test-*.sh, so a
script whose only test is a checks.yml step landed untested and reddened main
(5d52181bc on 2026-10-30, 8d6057fb7 on 10-31). pre-push now runs the
checks.yml shell tests that name a changed script, on the pushed commit's
bytes. This drives the real hook against a scratch repo whose scripts and
checks.yml are fixtures.

THE CONTROL COMES FIRST. test-other.sh fails whenever README.md says "red",
and the first push makes it say "red" while touching no script. If selection
did not skip the leg, that push would run test-other.sh and could be refused.

Run: python3 scripts/git-hooks/test_pre_push_script_tests.py   (exit 0 = pass)
"""
import os
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
HOOK = os.path.join(ROOT, "scripts", "git-hooks", "pre-push")

CHECKS = """jobs:
  checks:
    steps:
      - run: |
          ./scripts/test-widget.sh
          bash scripts/test-other.sh && bash scripts/test-env.sh
      # ./scripts/test-commented.sh is not a step
      - run: bash scripts/test-unrelated.sh
"""
WIDGET = "#!/usr/bin/env bash\necho GOOD\n"
TEST_WIDGET = """#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
[ "$(bash scripts/widget.sh)" = GOOD ] || { echo "FAIL: widget.sh did not say GOOD"; exit 1; }
echo "test-widget: 1 passed, 0 failed"
"""
# Names widget.sh, so a widget change selects it; red while README says red.
TEST_OTHER = """#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
# also exercises scripts/widget.sh
if grep -q red README.md; then echo "FAIL: the readme is red"; exit 1; fi
echo "test-other: 1 passed, 0 failed"
"""
# Fails if the hook handed it the pusher's amux session or home.
TEST_ENV = """#!/usr/bin/env bash
set -euo pipefail
# runs beside scripts/widget.sh
[ -z "${AMUX_URL:-}" ] || { echo "FAIL: AMUX_URL reached the test"; exit 1; }
[ "$HOME" != "$PUSHER_HOME" ] || { echo "FAIL: the pusher's HOME reached the test"; exit 1; }
echo "test-env: 1 passed, 0 failed"
"""

# Names no script; red while README says red. Selection must leave it out.
TEST_UNRELATED = """#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
if grep -q red README.md; then echo "FAIL: unrelated is red"; exit 1; fi
echo "test-unrelated: 1 passed, 0 failed"
"""

# A unittest file run as `python3`, naming gadget.sh: one case always fails
# (as test-cargo-budget.py's /proc case does on a Mac), one fails when
# gadget.sh says BAD.
TEST_GADGET = """import subprocess, unittest


class Gadget(unittest.TestCase):
    def test_always_red_here(self):
        self.fail("this platform cannot run it")

    def test_gadget_says_good(self):
        out = subprocess.run(["bash", "scripts/gadget.sh"], capture_output=True, text=True).stdout
        self.assertEqual(out.strip(), "GOOD")


if __name__ == "__main__":
    unittest.main()
"""

passed = failed = 0


def check(label, got, want):
    global passed, failed
    if got == want:
        print("  ok    %-62s %s" % (label, got))
        passed += 1
    else:
        print("  FAIL  %-62s got %s want %s" % (label, got, want))
        failed += 1


def git(work, *args, env=None):
    e = {k: v for k, v in os.environ.items()
         if k not in ("AMUX_SESSION", "AMUX_SKIP_SCRIPT_TESTS", "AMUX_SKIP_SPA_GATES")}
    e.update({"GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t",
              "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@t", "HOME": work,
              "PUSHER_HOME": work, "AMUX_URL": "https://127.0.0.1:9"})
    if env:
        e.update(env)
    return subprocess.run(["git", "-C", work] + list(args),
                          capture_output=True, text=True, timeout=600, env=e)


def write(work, rel, text):
    p = os.path.join(work, rel)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    open(p, "w").write(text)


def commit(work, msg, *paths):
    git(work, "add", *paths, "--")
    git(work, "commit", "-qm", msg)


def main():
    tmp = tempfile.mkdtemp(prefix="prepush-script-tests-")
    try:
        origin = os.path.join(tmp, "origin.git")
        work = os.path.join(tmp, "work")
        subprocess.run(["git", "init", "-q", "--bare", "-b", "main", origin], check=True)
        subprocess.run(["git", "init", "-q", "-b", "main", work], check=True)
        git(work, "remote", "add", "origin", origin)
        write(work, "README.md", "red\n")
        write(work, ".github/workflows/checks.yml", CHECKS)
        write(work, "scripts/widget.sh", WIDGET)
        write(work, "scripts/test-widget.sh", TEST_WIDGET)
        write(work, "scripts/test-other.sh", TEST_OTHER)
        write(work, "scripts/test-env.sh", TEST_ENV)
        write(work, "scripts/test-unrelated.sh", TEST_UNRELATED)
        commit(work, "fixture", ".")
        shutil.copy(HOOK, os.path.join(work, ".git", "hooks", "pre-push"))
        os.chmod(os.path.join(work, ".git", "hooks", "pre-push"), 0o755)
        # A first push has no tip to compare with, so a red cannot be shown to
        # be new (AF-1128: this refused every fixture repo's seed push).
        r = git(work, "push", "origin", "main")
        check("a first push with a red test is allowed", r.returncode, 0)
        check("and says it could not compare", "verdict=script_tests_unmeasured" in r.stderr, True)
        write(work, "README.md", "fine\n")
        commit(work, "greens the fixture", "README.md")
        check("seed push is allowed", git(work, "push", "-q", "origin", "main").returncode, 0)

        # THE CONTROL: touches no script and turns test-other.sh red.
        write(work, "README.md", "red\n")
        commit(work, "unrelated: touches no script", "README.md")
        r = git(work, "push", "origin", "main")
        check("push touching no script is allowed", r.returncode, 0)
        check("and the leg did not run", "script tests on" in r.stderr, False)

        # THE REFUSAL, on the pushed bytes: the worktree goes back to GOOD
        # before pushing, so a leg reading the worktree would pass.
        write(work, "scripts/widget.sh", "#!/usr/bin/env bash\necho BAD\n")
        commit(work, "breaks widget.sh", "scripts")
        write(work, "scripts/widget.sh", WIDGET)
        r = git(work, "push", "origin", "main")
        check("push breaking a script's checks.yml test is refused", r.returncode != 0, True)
        if r.returncode == 0:
            print("  hook stderr:\n    " + "\n    ".join(r.stderr.strip().splitlines()[-12:]))
        tail = r.stderr.split("BLOCKED")[-1]
        check("refusal names the failing test", "scripts/test-widget.sh" in tail, True)
        check("and quotes its output", "widget.sh did not say GOOD" in tail, True)
        check("a red already on the remote is not blamed on this push",
              "scripts/test-other.sh" in tail, False)
        check("it counts that red as already failing",
              "1 failing from this push, 1 already failing on the remote" in r.stderr, True)
        check("the test saw no amux session and a scratch HOME",
              "AMUX_URL reached" in r.stderr or "pusher's HOME reached" in r.stderr, False)
        check("a test naming no changed script is not run", "3 of 4 wired tests" in r.stderr, True)
        check("refusal names the override", "AMUX_SKIP_SCRIPT_TESTS" in r.stderr, True)
        check("verdict field", "verdict=script_tests_fail" in r.stderr, True)

        # THE ESCAPE (ethos rule 3), then a fix that only inherits a red.
        check("override lands it anyway",
              git(work, "push", "origin", "main", env={"AMUX_SKIP_SCRIPT_TESTS": "1"}).returncode, 0)
        git(work, "checkout", "--", ".")
        write(work, "scripts/widget.sh", "#!/usr/bin/env bash\n# fixed\necho GOOD\n")
        commit(work, "fixes widget.sh", "scripts")
        r = git(work, "push", "origin", "main")
        check("a push whose only red is inherited is allowed", r.returncode, 0)
        check("and says the tests ran", "verdict=script_tests_pass" in r.stderr, True)
        check("and how many it selected", "3 of 4 wired tests" in r.stderr, True)
        # Which test took the time is in the summary (AF-1197).
        check("and names its slowest tests", "(slowest test-" in r.stderr, True)

        # A changed hook runs the hook tests that name it (AF-1128), and one
        # that names another hook stays out.
        write(work, "scripts/git-hooks/thing", "#!/bin/sh\nexit 0\n")
        write(work, "scripts/git-hooks/other", "#!/bin/sh\nexit 0\n")
        write(work, "scripts/git-hooks/test_thing.py",
              "import os, sys\n# tests scripts/git-hooks/thing\nsys.exit(1 if open('scripts/git-hooks/thing').read().count('BAD') else 0)\n")
        write(work, "scripts/git-hooks/test_other.py",
              "import sys\n# tests scripts/git-hooks/other\nsys.exit(1 if open('scripts/git-hooks/th' + 'ing').read().count('BAD') else 0)\n")
        commit(work, "adds hooks", "scripts")
        check("adding the hooks is allowed", git(work, "push", "origin", "main").returncode, 0)
        write(work, "scripts/git-hooks/thing", "#!/bin/sh\n# BAD\nexit 0\n")
        commit(work, "breaks thing", "scripts")
        r = git(work, "push", "origin", "main")
        check("a change a hook test rejects is refused", r.returncode != 0, True)
        check("the refusal names that test", "scripts/git-hooks/test_thing.py" in r.stderr.split("BLOCKED")[-1], True)
        check("a test of another hook did not run", "scripts/git-hooks/test_other.py" in r.stderr, False)

        # A `python3 scripts/test-x.py` step is wired too, and a test that
        # already fails on the remote for one case is still refused for a new
        # one (AF-1197: bfc81b6d5 broke test-cargo-budget.py, which this leg
        # did not match, and on a Mac that file always fails its /proc case).
        write(work, "scripts/gadget.sh", WIDGET)
        write(work, "scripts/test-gadget.py", TEST_GADGET)
        write(work, ".github/workflows/checks.yml", CHECKS + "      - run: python3 scripts/test-gadget.py\n")
        commit(work, "adds gadget", ".")
        check("adding the gadget is allowed with the override",
              git(work, "push", "origin", "main", env={"AMUX_SKIP_SCRIPT_TESTS": "1"}).returncode, 0)
        write(work, "scripts/gadget.sh", "#!/usr/bin/env bash\n# reworded\necho GOOD\n")
        commit(work, "rewords gadget.sh", "scripts")
        r = git(work, "push", "origin", "main")
        check("a python3 step that names a changed script runs",
              "0 failing from this push, 1 already failing on the remote" in r.stderr, True)
        check("its case that also fails on the remote does not block", r.returncode, 0)
        write(work, "scripts/gadget.sh", "#!/usr/bin/env bash\necho BAD\n")
        commit(work, "breaks gadget.sh", "scripts")
        r = git(work, "push", "origin", "main")
        tail = r.stderr.split("BLOCKED")[-1]
        check("a new failing case in an already-red test is refused", r.returncode != 0, True)
        check("the refusal names the new case", "test_gadget_says_good" in tail, True)
        check("and says why that case failed", "'BAD' != 'GOOD'" in tail, True)
        check("and not the case the remote shares", "test_always_red_here" in tail, False)

        # A changed source file runs the script test that names its full path,
        # and a `node scripts/test-x.mjs` step is wired (velocity audit 12-18:
        # a service worker change reddened main's checks for three commits).
        git(work, "checkout", "--", ".")
        write(work, "scripts/gadget.sh", "#!/usr/bin/env bash\necho GOOD\n")
        write(work, "app/static/sw.js", "// exit: leave it to the browser\n")
        write(work, "lib/static/sw.js", "// another file of the same name\n")
        write(work, "scripts/test-contract.mjs",
              "import { readFileSync } from 'node:fs';\n"
              "if (!readFileSync('app/static/sw.js', 'utf8').includes('exit:')) { console.error('FAIL: the contract'); process.exit(1); }\n")
        write(work, ".github/workflows/checks.yml", CHECKS + "      - run: node scripts/test-contract.mjs\n")
        commit(work, "adds a contract test", ".")
        check("adding the contract test is allowed", git(work, "push", "origin", "main").returncode, 0)
        write(work, "lib/static/sw.js", "// changed\n")
        commit(work, "changes a same-named file", "lib")
        r = git(work, "push", "origin", "main")
        check("a same-named file elsewhere selects nothing", "script tests on" in r.stderr, False)
        write(work, "app/static/sw.js", "// answered from the cache\n")
        commit(work, "breaks the contract", "app")
        r = git(work, "push", "origin", "main")
        check("a source change its script test rejects is refused", r.returncode != 0, True)
        check("the refusal names that test", "scripts/test-contract.mjs" in r.stderr.split("BLOCKED")[-1], True)

        # A one-line wrapper that only names the file it runs is selected by what
        # that file names (797ea13a1: test-cli-install.sh over tests/cli_install.py).
        git(work, "checkout", "--", ".")
        write(work, "app/static/sw.js", "// exit: leave it to the browser\n")
        write(work, "scripts/installer.sh", WIDGET)
        write(work, "scripts/test-wrapper.sh", "#!/usr/bin/env bash\npython3 tests/wrapped.py\n")
        write(work, "tests/wrapped.py",
              "import sys\nsys.exit('BAD' in open('scripts/installer.sh').read())\n")
        write(work, ".github/workflows/checks.yml", CHECKS + "      - run: ./scripts/test-wrapper.sh\n")
        commit(work, "adds a wrapped test", ".")
        check("adding the wrapped test is allowed", git(work, "push", "origin", "main").returncode, 0)
        write(work, "scripts/installer.sh", "#!/usr/bin/env bash\necho BAD\n")
        commit(work, "breaks the installer", "scripts")
        r = git(work, "push", "origin", "main")
        check("a change the wrapped test rejects is refused", r.returncode != 0, True)
        check("the refusal names the wrapper", "scripts/test-wrapper.sh" in r.stderr.split("BLOCKED")[-1], True)

        # A test that fails once and passes when run again on the same commit is
        # named and does not block (2026-12-25: one land refused three times by
        # three different slow tests cut under load, each green on rerun).
        git(work, "checkout", "--", ".")
        write(work, "scripts/installer.sh", WIDGET)
        mark = os.path.join(tmp, "flake-ran-once")
        write(work, "scripts/flaky.sh", WIDGET)
        write(work, "scripts/test-flaky.sh",
              "#!/usr/bin/env bash\n# tests scripts/flaky.sh\n"
              "if [ ! -e %s ]; then touch %s; echo 'FAIL: cut under load'; exit 1; fi\necho ok\n" % (mark, mark))
        write(work, ".github/workflows/checks.yml", CHECKS + "      - run: ./scripts/test-wrapper.sh\n"
              "      - run: bash scripts/test-flaky.sh\n")
        commit(work, "adds a flaky test", ".")
        check("adding the flaky test is allowed",
              git(work, "push", "origin", "main", env={"AMUX_SKIP_SCRIPT_TESTS": "1"}).returncode, 0)
        write(work, "scripts/flaky.sh", "#!/usr/bin/env bash\n# reworded\necho GOOD\n")
        commit(work, "rewords flaky.sh", "scripts")
        r = git(work, "push", "origin", "main")
        check("a test that passes on rerun does not block", r.returncode, 0)
        check("and is named as flaky", "test-flaky.sh failed once and passed on rerun" in r.stderr
              and "verdict=script_tests_flaky" in r.stderr, True)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)

    # Several tests run at once, each on its own copy of the tree. The two meet:
    # each leaves its name and waits for the other's, so one after the other the
    # first gives up. Each also refuses a tree the other has written in.
    tmp = tempfile.mkdtemp(prefix="amux-script-tests-meet-")
    before = os.getcwd()
    try:
        meet = os.path.join(tmp, "meet")
        repo = os.path.join(tmp, "repo")
        os.makedirs(meet)
        os.makedirs(os.path.join(repo, "scripts"))
        for me, other in (("a", "b"), ("b", "a")):
            with open(os.path.join(repo, "scripts", "test-%s.sh" % me), "w") as fh:
                fh.write("set -eu\n[ ! -e used ] || { echo 'FAIL: shared tree'; exit 1; }\ntouch used '%s/%s'\n"
                         "for _ in $(seq 100); do [ -e '%s/%s' ] && exit 0; sleep 0.1; done\n"
                         "echo 'FAIL: ran alone'; exit 1\n" % (meet, me, meet, other))
        git(repo, "init", "-q")
        git(repo, "add", ".")
        git(repo, "-c", "user.name=t", "-c", "user.email=t@example.test", "commit", "-qm", "two")
        os.chdir(repo)
        import importlib.machinery
        import importlib.util
        loader = importlib.machinery.SourceFileLoader("pre_push_under_test", HOOK)
        mod = importlib.util.module_from_spec(importlib.util.spec_from_loader("pre_push_under_test", loader))
        loader.exec_module(mod)
        secs = {}
        check("two script tests run at once, each on its own tree",
              mod._script_test_failures("HEAD", ["scripts/test-a.sh", "scripts/test-b.sh"], secs), [])
        check("and each one's time is kept", sorted(secs), ["scripts/test-a.sh", "scripts/test-b.sh"])
        check("a tree that cannot be read is not a pass",
              mod._script_test_failures("no-such-commit", ["scripts/test-a.sh"]), None)

        import contextlib
        import io
        import json
        import time

        # The CLI sits at the root and chose no test: a runner runs every test that
        # runs it, and past the cap; a shared Mac does neither.
        shown = {".github/workflows/checks.yml": "      - run: bash scripts/test-cli.sh\n      - run: bash scripts/test-pwd.sh\n      - run: python3 scripts/test-py.py\n      - run: bash scripts/test-far.sh\n",
                 "scripts/test-cli.sh": 'AMUX="$ROOT/amux"\n', "scripts/test-pwd.sh": 'AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"\n',
                 "scripts/test-py.py": 'os.path.join(HERE, "amux")\n',
                 "scripts/test-far.sh": 'cd ~/Dev/amux/work; ls .amux; ssh box amux-server\n'}
        real_show, mod._git_show = mod._git_show, lambda sha, path: shown.get(path, "")
        os.environ["AMUX_LAND_GATE_ONE_BUILD"] = "1"
        check("on a runner a CLI change selects the tests that run the CLI, and not one that only says amux",
              mod._script_tests_for("HEAD", ["amux"])[0], ["scripts/test-cli.sh", "scripts/test-pwd.sh", "scripts/test-py.py"])
        many = ["scripts/test-%02d.sh" % i for i in range(10)]
        shown["scripts/ci-checks-durations.json"] = json.dumps({"seconds": {"step %d" % i: 200 - 10 * i for i in range(10)}})
        steps = "".join("      - name: step %d\n        run: bash %s\n" % (i, t) for i, t in enumerate(many))
        said = io.StringIO()
        with contextlib.redirect_stderr(said):
            kept = mod._cli_tests_in_budget("HEAD", steps, many)
        check("the quickest CLI tests that fit in the budget are kept", kept, many[:5:-1])
        check("and the ones left to main are named", all(os.path.basename(t) in said.getvalue() for t in many[:6]), True)
        # On a runner: longest first, the ones that fail beside others last and one at a time, and a
        # copy that is a repository with an identity, as main's checks have.
        order, busy, seen = [], [0], []
        real_one, real_slow, real_alone = mod._run_script_test, mod._SLOW_TESTS, mod._TESTS_ALONE
        mod._SLOW_TESTS, mod._TESTS_ALONE = {"slow": 9}, {"alone": "why"}

        def one(sha, t):
            busy[0] += 1
            order.append(t)
            time.sleep(0.2)
            seen.append((t, busy[0]))
            busy[0] -= 1
            return None, 0.2
        mod._run_script_test = one
        mod._script_test_failures("HEAD", ["a", "alone", "b", "slow"], {})
        mod._run_script_test, mod._SLOW_TESTS, mod._TESTS_ALONE = real_one, real_slow, real_alone
        check("the slowest starts first and the lone one last", (order[0], order[-1]), ("slow", "alone"))
        check("the lone one has the machine to itself, the others share it", (dict(seen)["alone"], max(n for _, n in seen) > 1), (1, True))
        check("every test named for either list exists", [t for t in (*real_slow, *real_alone) if not os.path.exists(os.path.join(ROOT, t))], [])
        open("scripts/test-repo.sh", "w").write("#!/usr/bin/env bash\nset -e\ngit rev-parse HEAD\ngit commit -q --allow-empty -m x\n")
        git_env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        subprocess.run("git add -A && git -c user.name=t -c user.email=t@t commit -qnm repo", shell=True, check=True, env=git_env)
        check("a test on a runner has a repository and an identity", mod._script_test_failures("HEAD", ["scripts/test-repo.sh"], {}), [])
        ran_n = []
        real_for, real_run = mod._script_tests_for, mod._script_test_failures
        mod._script_tests_for = lambda sha, touched: (["scripts/test-%d.sh" % i for i in range(20)], 20)
        mod._script_test_failures = lambda sha, tests, secs=None: ran_n.append(len(tests)) or []
        mod._script_tests_gate([("HEAD", "HEAD", ["amux"])])
        del os.environ["AMUX_LAND_GATE_ONE_BUILD"]
        mod._script_tests_gate([("HEAD", "HEAD", ["amux"])])
        check("a runner runs all 20 chosen tests, a shared Mac the first 12", ran_n, [20, 12])
        mod._script_tests_for, mod._script_test_failures = real_for, real_run
        check("on a shared Mac a CLI change selects none of them", mod._script_tests_for("HEAD", ["amux"])[0], [])
        mod._git_show = real_show

        # The steps of checks.yml that run no scripts/test-* file, on a runner only.
        for d in (".github/workflows", "tests", "src/a", "src/b"):
            os.makedirs(d, exist_ok=True)
        for p, body in {
            ".github/workflows/checks.yml": """jobs:
  checks:
    steps:
      - name: verbs
        run: node --test tests/verbs.test.mjs
      - name: folded
        run: >-
          bash tests/folded.sh
          'two words'
      - name: block
        run: |
          set -uo pipefail
          bash tests/block.sh
      - name: a container
        run: docker run -v "$PWD":/w ubuntu bash /w/tests/verbs.test.mjs
      - name: only in a run
        run: python3 tests/verbs.py --out "$RUNNER_TEMP/x"
      - name: a script test
        run: bash scripts/test-a.sh
  other:
    steps:
      - uses: actions/checkout@v4
""",
            "tests/verbs.test.mjs": "read(join('src', 'a', 'verbs.rs')); // and mod.rs\n",
            "tests/folded.sh": "[ \"$1\" = 'two words' ] || { echo 'FAIL: argument'; exit 1; }; cat src/a/mod.rs; echo; echo 'CANNOT RUN: no such tool'; exit 77\n",
            "tests/block.sh": "cat src/b/mod.rs; [ ! -e red ] || { echo 'not ok 3 - the new case'; exit 1; }\n",
            "src/a/verbs.rs": "x", "src/a/mod.rs": "x", "src/b/mod.rs": "x"}.items():
            open(p, "w").write(body)

        def saved(msg):
            subprocess.run("git add -A && git -c user.name=t -c user.email=t@t commit -qm " + msg, shell=True, check=True, env=git_env)
            return subprocess.run(["git", "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()

        def gate(*ref):
            said = io.StringIO()
            with contextlib.redirect_stderr(said):
                return mod._script_tests_gate([ref]), said.getvalue()
        good = saved("steps")
        check("a shared Mac picks none of them", mod._script_tests_for("HEAD", ["src/a/verbs.rs"])[0], [])
        os.environ["AMUX_LAND_GATE_ONE_BUILD"] = "1"
        steps_for = lambda *p: mod._script_tests_for("HEAD", list(p))[0]
        check("a runner picks the step whose test names the changed file by its own name", steps_for("src/a/verbs.rs"), ["step: verbs"])
        check("a name two files share counts only by its path", steps_for("src/a/mod.rs"), ["step: folded"])
        check("a changed test picks its step, and no container is picked", steps_for("tests/verbs.test.mjs"), ["step: verbs"])
        check("nor a step only a workflow run can do", [s for s in mod._other_steps("HEAD") if "only in" in s or "container" in s], [])
        rc, said = gate(good, good, ["src/a/mod.rs"])
        check("a step runs as written, and one that lacks a tool is named: no failure and no pass",
              (rc, "folded (no such tool) verdict=script_tests_cannot_run" in said), (0, True))
        open("red", "w").write("x")
        bad = saved("red")
        rc, said = gate(bad, good, ["src/b/mod.rs"])
        check("a step the push breaks is refused, and its case is named", (rc, "the new case" in said), (1, True))
        check("one main already fails is not", gate(bad, bad, ["src/b/mod.rs"])[0], 0)
        limit, mod._STEPS_WALL_S = mod._STEPS_WALL_S, 1
        said = io.StringIO()
        with contextlib.redirect_stderr(said):
            check("a step over the time limit is left to main", steps_for("src/a/verbs.rs"), [])
        check("and named", "main runs the other 1: verbs" in said.getvalue(), True)
        mod._STEPS_WALL_S = limit
        del os.environ["AMUX_LAND_GATE_ONE_BUILD"]

        # A test out of time here blames the push only when the remote's copy is
        # quick: on 2026-12-24 an overloaded Mac refused a change the runner passed.
        first = subprocess.run(["git", "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()
        mod._script_tests_for = lambda sha, touched: (["scripts/test-x.sh"], 1)
        mod._SCRIPT_TEST_TIMEOUT_S = 300
        out_of_time = [("scripts/test-x.sh", "did not finish in 300s", set())]

        def judged(remote_secs, mine=out_of_time, theirs=()):
            def ran(sha, tests, secs=None):
                secs["scripts/test-x.sh"] = 300 if sha == "pushed" else remote_secs
                return list(mine) if sha == "pushed" else list(theirs)
            mod._script_test_failures = ran
            err = io.StringIO()
            with contextlib.redirect_stderr(err):
                rc = mod._script_tests_gate([("pushed", first, [])])
            return rc, "too_slow_to_judge" in err.getvalue()
        check("out of time while the remote's copy took 241 s: not this push's fault", judged(241), (0, True))
        check("out of time while the remote's copy took 5 s: a hang, refused", judged(5), (1, False))
        check("a real failure is refused however slow the remote is",
              judged(290, [("scripts/test-x.sh", "FAIL: x", {"x"})]), (1, False))
        check("out of time on both is inherited", judged(300, theirs=out_of_time), (0, False))

        # What a test starts ends with it, on a timeout and on a normal exit
        # (MSG-160038: a timed-out test left a land and a looping hook for two days).
        import time

        def ended(pid_file):
            pid = int(open(pid_file).read())
            for _ in range(50):
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    return True
                time.sleep(0.1)
            os.kill(pid, 9)
            return False

        slow, left = os.path.join(tmp, "slow.pid"), os.path.join(tmp, "left.pid")
        try:
            mod._run_and_end_group(["bash", "-c", "sleep 300 & echo $! > '%s'; wait" % slow], tmp, dict(os.environ), 3)
            timed_out = False
        except subprocess.TimeoutExpired:
            timed_out = True
        check("a test past its limit still reads as a timeout", timed_out, True)
        check("and what it started is ended with it", ended(slow), True)
        t0 = time.monotonic()
        got = mod._run_and_end_group(
            ["bash", "-c", "sleep 300 & echo $! > '%s'; echo out; echo err >&2; exit 3" % left], tmp, dict(os.environ), 60)
        check("a test that leaves a child behind keeps its own result", got, (3, "out\nerr\n"))
        check("and is not waited on for that child", time.monotonic() - t0 < 30, True)
        check("whose process is ended", ended(left), True)
    finally:
        os.chdir(before)
        shutil.rmtree(tmp, ignore_errors=True)

    print("\npre-push script tests: %d passed, %d failed" % (passed, failed))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
