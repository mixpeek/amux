#!/usr/bin/env python3
"""A copy got ready during the wait is used only when it is exactly what was checked. `gh`, `security`
and `codesign` are stand-ins; the rest is the shipped code."""
import importlib.util
import io
import json
import os
import subprocess
import sys
import unittest
from contextlib import redirect_stdout

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import deploy_ready as D  # noqa: E402

spec = importlib.util.spec_from_file_location("hosted_tests", os.path.join(HERE, "test-deploy-hosted.py"))
T = importlib.util.module_from_spec(spec)
spec.loader.exec_module(T)
A = T.SHA


class Ready(unittest.TestCase):
    gh_says = T.Race.gh_says

    def setUp(self):
        T.Race.setUp(self)
        self.ready = self.d + "/ready"
        os.environ["AMUX_DEPLOY_READY_DIR"] = self.ready
        self.got = self.d + "/target/ready"
        self.file(A)
        self.tool("security", "echo '1) 00 \"amux-dev\"'")
        self.tool("codesign", 'for f; do :; done; printf signed >> "$f"')

    def tearDown(self):
        os.environ.pop("AMUX_DEPLOY_READY_DIR", None)
        T.Race.tearDown(self)

    def tool(self, name, body):
        p = os.path.join(self.bin, name)
        with open(p, "w") as f:
            f.write("#!/bin/sh\n%s\n" % body)
        os.chmod(p, 0o755)

    def file(self, sha):
        d = os.path.join(self.cache, sha)
        os.makedirs(d, exist_ok=True)
        for n, b in self.good.items():
            with open(os.path.join(d, n), "wb") as f:
                f.write(b)

    def prepare(self, sha=A, live="", repo=""):
        buf = io.StringIO()
        with redirect_stdout(buf):
            rc = D.prepare(repo or self.d, sha, [], self.cache, live)
        return rc, buf.getvalue()

    def take(self, sha=A):
        buf = io.StringIO()
        with redirect_stdout(buf):
            rc = D.take(sha, self.got)
        return rc, buf.getvalue()

    def refused(self, why):
        rc, log = self.take()
        self.assertEqual(rc, 1, why)
        self.assertIn("verdict=deploy_ready_refused", log, why)
        self.assertFalse(os.path.exists(self.got), why + ": a program was handed over")
        self.assertFalse(os.path.exists(os.path.join(self.ready, A)), why + ": it was kept")

    def test_checked_signed_and_handed_over_once(self):
        rc, log = self.prepare()
        self.assertEqual(rc, 0, log)
        self.assertIn("verdict=deploy_ready_prepared", log)
        self.assertEqual(os.stat(self.ready).st_mode & 0o777, 0o700)
        rc, out = self.take()
        self.assertEqual(rc, 0, out)
        self.assertEqual(open(self.got, "rb").read(), T.SERVER + b"signed")
        self.assertEqual(out.split(), [D.digest(self.got), "amux-dev/com.amux.server-rs", A])
        self.assertTrue(os.access(self.got, os.X_OK))
        self.assertEqual(self.take(), (1, ""), "it can be used twice")
        args = open(self.d + "/gh.args").read()
        self.assertIn("--source-digest " + A, args)
        self.assertIn("--deny-self-hosted-runners", args)

    def test_what_does_not_match_is_deleted_and_not_used(self):
        def edit(**k):
            p = os.path.join(self.ready, A, "ready.json")
            facts = {**json.load(open(p)), **k}
            json.dump(facts, open(p, "w"))
        cases = {
            "another program": lambda: open(os.path.join(self.ready, A, "amux-server"), "ab").write(b"x"),
            "another commit": lambda: edit(sha="b" * 40),
            "another workflow": lambda: edit(workflow="mixpeek/amux/.github/workflows/other.yml@refs/heads/main"),
            "another ref": lambda: edit(workflow=D.SIGNER.replace("main", "x")),
            "no commit built": lambda: edit(built=""),
            "no record": lambda: os.unlink(os.path.join(self.ready, A, "ready.json")),
            "a folder others can write": lambda: os.chmod(self.ready, 0o770),
            "a copy's folder others can write": lambda: os.chmod(os.path.join(self.ready, A), 0o777),
        }
        for why, tamper in cases.items():
            self.assertEqual(self.prepare()[0], 0, why)
            tamper()
            self.refused(why)
            os.chmod(self.ready, 0o700)

    def test_a_file_that_is_not_attested_leaves_nothing(self):
        self.gh_says(0, "[]")
        rc, log = self.prepare()
        self.assertEqual(rc, 1)
        self.assertIn("(attestation_unread)", log)
        self.assertEqual(self.take(), (1, ""))
        self.assertEqual([n for n in os.listdir(self.ready) if n != ".lock"], [])

    def test_a_folder_others_can_open_is_not_used_to_prepare(self):
        os.mkdir(self.ready)
        os.chmod(self.ready, 0o755)
        self.assertIn("verdict=deploy_ready_folder_refused", self.prepare()[1])
        self.assertEqual(os.listdir(self.ready), [])

    def test_it_is_signed_by_the_builders_own_step(self):
        how = lambda: subprocess.run(["bash", os.path.join(HERE, "deploy-sign.sh"), "how"], capture_output=True, text=True).stdout.strip()
        self.prepare()
        self.assertEqual(self.take()[1].split()[1], how())
        self.assertEqual(how(), "amux-dev/com.amux.server-rs")
        for f in ("rust-auto-build.sh", "deploy_ready.py"):
            with open(os.path.join(HERE, f)) as s:
                self.assertNotRegex(s.read(), r'codesign"?,? ?"?--force', f + " signs by itself")

    def test_no_signing_identity_says_so(self):
        self.tool("security", "echo '0 valid identities found'")
        self.prepare()
        self.assertEqual(self.take()[1].split()[1], "-")

    def test_it_is_thrown_away_when_the_live_server_moved_past_it_or_another_waits(self):
        repo, env = self.d + "/repo", {**os.environ, "GIT_CONFIG_GLOBAL": "/dev/null"}
        def git(*a):
            return subprocess.run(["git", "-C", repo, "-c", "user.name=t", "-c", "user.email=t@t", *a],
                                  check=True, capture_output=True, text=True, env=env).stdout.strip()
        os.makedirs(repo)
        git("init", "-q", "-b", "main")
        shas = []
        for m in ("one", "two", "three"):
            git("commit", "-q", "--allow-empty", "-m", m)
            shas.append(git("rev-parse", "HEAD"))
        one, two, three = shas
        there = lambda: sorted(n for n in os.listdir(self.ready) if n != ".lock")
        for s in (one, two):
            self.file(s)
        self.gh_says(0, T.answer(sourceRepositoryDigest=two))
        self.prepare(two, live=one, repo=repo)
        self.assertEqual(there(), [two])
        self.prepare(three, live=one, repo=repo)
        self.assertEqual(there(), [], "another commit waits now")
        self.prepare(two, live=one, repo=repo)
        self.prepare(two, live=three, repo=repo)
        self.assertEqual(there(), [], "the live server contains it")


if __name__ == "__main__":
    unittest.main()
