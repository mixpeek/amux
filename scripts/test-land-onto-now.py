#!/usr/bin/env python3
"""A land that waited is checked on main as it is when its machine is free (land_gate.onto_now), in real repositories."""
import os, subprocess, sys, tempfile, unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import land_gate as g  # noqa: E402

for k in [k for k in os.environ if k.startswith(("GIT_AUTHOR_", "GIT_COMMITTER_"))]:
    del os.environ[k]   # a worker's own name would sign what Ann wrote here
os.environ.update(GIT_COMMITTER_NAME="gate", GIT_COMMITTER_EMAIL="gate@example.com")


class OntoNow(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.mkdtemp(prefix="onto-now-")
        self.up, self.repo = os.path.join(self.d, "up"), os.path.join(self.d, "repo")
        self.log, g.LOG = g.LOG, os.path.join(self.d, "log")
        self.addCleanup(setattr, g, "LOG", self.log)
        subprocess.run(["git", "init", "-q", "-b", "main", self.up], check=True)
        self.put(self.up, "one", "a\nb\nc\n", "start")
        subprocess.run(["git", "clone", "-q", self.up, self.repo], check=True)
        self.base = self.sha(self.repo, "HEAD")

    def git(self, at, *a):
        return subprocess.run(["git", "-C", at, "-c", "user.name=Ann", "-c", "user.email=ann@example.com", "-c", "core.hooksPath=/dev/null", *a],
                              check=True, capture_output=True, text=True).stdout.strip()

    def sha(self, at, ref):
        return self.git(at, "rev-parse", ref)

    def put(self, at, name, text, msg):
        with open(os.path.join(at, name), "w") as f:
            f.write(text)
        self.git(at, "add", name)
        self.git(at, "commit", "-qm", msg)
        return self.sha(at, "HEAD")

    def test_each_commit_is_put_on_todays_main_with_its_own_words(self):
        self.put(self.repo, "two", "x\n", "feat: two\n\nRevert: git revert")
        mine = self.put(self.repo, "one", "a\nb\nc\nd\n", "fix: one")
        now = self.put(self.up, "three", "y\n", "main moved")
        dirty = os.path.join(self.repo, "one")
        with open(dirty, "a") as f:
            f.write("a draft\n")
        base, head, why = g.onto_now(self.repo, self.base, mine)
        self.assertEqual((base, why), (now, ""))
        self.assertEqual(self.git(self.repo, "log", "--reverse", "--format=%s|%an", "%s..%s" % (base, head)), "feat: two|Ann\nfix: one|Ann")
        self.assertIn("Revert: git revert", self.git(self.repo, "log", "--format=%B", "%s..%s" % (base, head)))
        self.assertEqual(self.git(self.repo, "show", head + ":one"), "a\nb\nc\nd")
        self.assertEqual(self.git(self.repo, "show", head + ":three"), "y")
        self.assertEqual((self.sha(self.repo, "HEAD"), open(dirty).read()), (mine, "a\nb\nc\nd\na draft\n"), "the checkout is not touched")

    def test_main_that_did_not_move_changes_nothing(self):
        mine = self.put(self.repo, "two", "x\n", "two")
        self.assertEqual(g.onto_now(self.repo, self.base, mine), (self.base, mine, ""))

    def test_a_conflict_is_said_with_its_file_and_no_machine_is_asked(self):
        mine = self.put(self.repo, "one", "MINE\nb\nc\n", "mine")
        self.put(self.up, "one", "THEIRS\nb\nc\n", "theirs")
        self.assertEqual(g.onto_now(self.repo, self.base, mine)[2], "it no longer merges with main: one")
        asked = []
        v = self.wait(mine, lambda *a: asked.append(a) or {"verdict": "pool_pass"})
        self.assertEqual((v["verdict"], v["failing"], asked), ("pool_fail", ["it no longer merges with main: one"], []))

    def test_a_change_main_has_already_asks_no_machine(self):
        mine = self.put(self.repo, "two", "x\n", "two")
        self.put(self.up, "two", "x\n", "the same, landed another way")
        asked = []
        self.assertEqual((self.wait(mine, lambda *a: asked.append(a) or {})["verdict"], asked), ("pool_pass", []))

    def test_the_machine_is_asked_about_todays_main_and_a_short_wait_is_left_alone(self):
        mine = self.put(self.repo, "two", "x\n", "two")
        now = self.put(self.up, "three", "y\n", "main moved")
        asked = []
        self.wait(mine, lambda r, b, h: asked.append((b, h)) or {"verdict": "pool_pass"})
        self.assertEqual(asked[0][0], now)
        self.assertNotEqual(asked[0][1], mine)
        self.wait(mine, lambda r, b, h: asked.append((b, h)) or {"verdict": "pool_pass"}, waited=5)
        self.assertEqual(asked[1], (self.base, mine))

    def test_what_cannot_be_read_is_checked_as_it_was(self):
        mine = self.put(self.repo, "two", "x\n", "two")
        self.git(self.repo, "remote", "set-url", "origin", os.path.join(self.d, "gone"))
        self.assertEqual(g.onto_now(self.repo, self.base, mine), (self.base, mine, ""))
        self.assertIn("land_pool_onto_now result=unmeasured", open(g.LOG).read())

    def wait(self, mine, check, waited=600):
        q = os.path.join(self.d, "q")
        os.makedirs(os.path.join(q, "one"), exist_ok=True)
        t = [0.0]
        for k, v in {"pool_queue_dir": lambda: q, "slot_ci_wait": lambda *a: None, "hosted_rust_on": lambda *a: False, "release_priority": lambda: None,
                     "pool_claim": lambda rid: (t[0] >= waited, 1, "busy")}.items():
            self.addCleanup(setattr, g, k, getattr(g, k))
            setattr(g, k, v)
        return g.pool_one(self.repo, self.base, mine, sleep=lambda s: t.__setitem__(0, t[0] + s), clock=lambda: t[0], check=check)


if __name__ == "__main__":
    unittest.main()
