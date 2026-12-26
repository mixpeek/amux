#!/usr/bin/env python3
"""What may skip the hold that batches deploys, and that the builder holds and lets go."""
import contextlib
import io
import os
import re
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import deploy_urgent as U  # noqa: E402

ENV = {**os.environ, **{"GIT_%s_%s" % (a, b): "t@t" for a in ("AUTHOR", "COMMITTER") for b in ("NAME", "EMAIL")}}


class Urgent(unittest.TestCase):
    def setUp(self):
        t = tempfile.TemporaryDirectory()
        self.addCleanup(t.cleanup)
        self.r = t.name
        self.git("init", "-q", "-b", "main")
        self.last = self.commit("feat: one")

    def git(self, *a):
        return subprocess.run(["git", "-C", self.r, *a], check=True, capture_output=True, text=True, env=ENV).stdout.strip()

    def commit(self, msg):
        self.git("commit", "-q", "--allow-empty", "-m", msg)
        return self.git("rev-parse", "HEAD")

    def ask(self, red="", first=lambda *_: ""):
        return U.reason(self.r, self.last, self.git("rev-parse", "HEAD"), red, first)

    def test_ordinary_work_waits_and_its_revert_trailer_is_no_revert(self):
        self.commit("fix(x): y\n\nRevert: git revert this commit\nVision: A6")
        self.commit("feat: reverting a card shows who did it")
        self.assertEqual(self.ask(), "")

    def test_a_revert_anywhere_in_the_batch(self):
        for msg in ('Revert "feat: one"', "revert: feat: one", "revert(deploy): one", "fix: back out one\n\nThis reverts commit 0123456789ab."):
            self.commit(msg)
            self.commit("docs: later")
            self.assertIn("is a revert", self.ask(), msg)
            self.last = self.git("rev-parse", "HEAD")

    def test_what_turns_main_green(self):
        red = self.commit("feat: breaks the gate")
        self.assertEqual(U.reason(self.r, red, red, red, lambda *_: ""), "", "the red tip is live already")
        good = self.last
        self.commit("fix: the gate")
        self.assertIn("turns it green", self.ask(red))
        self.git("checkout", "-q", "--detach", good)
        self.commit("feat: beside the red one")
        self.assertEqual(self.ask(red), "", "main is still red elsewhere")

    def test_first(self):
        self.commit("feat: two")
        self.assertEqual(self.ask(first=lambda *_: "MSG-7"), "MSG-7 is set to First")

    def test_unreadable_is_not_urgent_and_says_so(self):
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            self.assertEqual(U.reason(self.r, "0" * 40, "HEAD"), "")
        self.assertIn("verdict=deploy_urgent_unread", err.getvalue())


class Hold(unittest.TestCase):
    """The shipped block of the builder, between its own markers in the text."""

    def hold(self, elapsed, load, subject="feat: two", **env):
        with tempfile.TemporaryDirectory() as d:
            u = Urgent()
            u.r = d + "/repo"
            os.makedirs(u.r)
            u.git("init", "-q", "-b", "main")
            last, head = u.commit("feat: one"), u.commit(subject)
            os.symlink(HERE, u.r + "/scripts")
            src = open(os.path.join(HERE, "rust-auto-build.sh")).read()
            block = re.search(r'(?ms)^  COOLDOWN_S="\$\{AMUX_RS_BUILD_COOLDOWN.*?^  fi\n  # A DEPLOY USED TO WAIT', src).group(0)
            sh = "set -euo pipefail\nLOG=%s/log; : > $LOG; STAMP=%s/stamp; REPO=%s; last=%s; head=%s; built_sha=$head\necho $(( $(date +%%s) - %d )) > ${STAMP}.adopted_at\n%s\necho DEPLOYS" % (
                d, d, u.r, last, head, elapsed, block)
            e = {k: v for k, v in ENV.items() if not k.startswith("AMUX_")}
            r = subprocess.run(["bash", "-c", sh], capture_output=True, text=True, timeout=60,
                               env={**e, "HOME": d, "AMUX_HOME": d, "AMUX_TEST_LOAD1": str(load), "AMUX_TEST_CORES": "10", **env})
            self.assertEqual(r.returncode, 0, r.stderr)
            return "DEPLOYS" in r.stdout, open(d + "/log").read()

    def test_the_hold(self):
        self.assertEqual(self.hold(600, 5)[0], True, "a quiet host: two minutes, as before")
        self.assertEqual(self.hold(60, 5)[0], False)
        held, log = self.hold(600, 40)
        self.assertEqual(held, False)
        self.assertRegex(log, "cooldown=1800s, host critical, load 40 on 10 cores.*verdict=deploy_held_to_batch")
        self.assertEqual(self.hold(1900, 40)[0], True, "the hold ends")
        self.assertEqual(self.hold(600, 40, AMUX_DEPLOY_CRITICAL_COOLDOWN_S="300")[0], True)
        self.assertEqual(self.hold(5, 40, AMUX_RS_BUILD_COOLDOWN="0")[0], True, "0 turns both off")

    def test_a_revert_goes_out_at_once(self):
        gone, log = self.hold(60, 40, 'Revert "feat: one"')
        self.assertEqual(gone, True, log)
        self.assertRegex(log, "is a revert verdict=deploy_urgent")


if __name__ == "__main__":
    unittest.main()
