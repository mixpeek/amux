#!/usr/bin/env python3
"""A leg that cannot run on this Mac waits for the runner pool. A whole rust.yml run, about 30 hosted
machines, starts only where the pool cannot serve the repository, and the log says so."""
import os
import re
import tempfile
import unittest

import sys
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "scripts"))
import land_gate as g  # noqa: E402

GREEN = {"rust": {"verdict": "rust_pass", "summary": "9 passed"}, "e2e": {"verdict": "e2e_pass"}}


class Door(unittest.TestCase):
    def setUp(self):
        d = tempfile.mkdtemp()
        self.t, self.whole_runs, self.pool_calls = 0.0, [], []
        self.fake(LOG=os.path.join(d, "log"), CI_RUST_MODE="always", pool_bar=lambda repo: "",
                  git=lambda *a, **k: "base\n", rust_filter=lambda *a, **k: ("x", []), crate_pkgs=lambda t: {},
                  ci_rust_leg=lambda *a, **k: self.whole_runs.append((a, k)) or {"verdict": "rust_pass"})
        self.fake_env(AMUX_LAND_GATE_WEIGHT="build", AMUX_LAND_CI_DIR=d)
        g._owner_waits["files"] = False

    def fake(self, **kw):
        for k, v in kw.items():
            self.addCleanup(setattr, g, k, getattr(g, k))
            setattr(g, k, v)

    def fake_env(self, **kw):
        for k, v in kw.items():
            was = os.environ.get(k)
            self.addCleanup(lambda k=k, was=was: os.environ.pop(k, None) if was is None else os.environ.__setitem__(k, was))
            os.environ[k] = v

    def pool_says(self, *answers):
        left = list(answers)

        def leg(repo, base, composed, sleep, clock, check, asked=None):
            self.pool_calls.append(asked)
            return dict(left.pop(0) if len(left) > 1 else left[0])
        self.fake(pool_leg=leg, pool_wait=lambda *a, _real=g.pool_wait, **k: _real(*a, sleep=self.sleep, clock=lambda: self.t))

    def sleep(self, s):
        self.t += s

    def log(self):
        with open(g.LOG) as f:
            return f.read()

    def test_a_dispatch_github_refuses_is_asked_again_from_the_same_place(self):
        self.pool_says({"verdict": "pool_fallback", "why": "dispatch failed"}, {"verdict": "pool_fallback", "why": "push failed"},
                       {"verdict": "pool_pass", "legs": GREEN})
        self.assertEqual(g.pool_wait(".", "b", "c")["verdict"], "pool_pass")
        self.assertEqual((len(self.pool_calls), len(set(self.pool_calls))), (3, 1))
        self.assertEqual(self.log().count("verdict=land_pool_retry"), 2)
        self.assertIn("why=dispatch_failed", self.log())

    def test_a_pool_that_never_answers_blocks_the_land(self):
        self.pool_says({"verdict": "pool_fallback", "why": "no free runner"})
        v = g.pool_wait(".", "b", "c")
        self.assertIn(v["verdict"], g.BLOCKING)
        self.assertIn("no free runner", v["why"])
        self.assertIn("verdict=land_pool_gave_up", self.log())

    def test_the_place_in_line_is_the_first_asking(self):
        seen = []
        self.fake(pool_claim=lambda rid: (seen.append(rid) or True, 1, ""))
        for asked in (5.0, 5.0, None):
            g.pool_one(".", "b", "c" * 40, clock=lambda: 9.0, check=lambda *a: {"verdict": "pool_pass"}, asked=asked)
        self.assertEqual([s.split("-")[0] for s in seen], ["5000", "5000", "9000"])

    def test_a_gate_weighed_build_joins_the_runner_line_when_its_rust_leaves_the_mac(self):
        self.assertTrue(g.join_ci_line(".", "main", ["crates/x.rs"], "ok"))
        self.assertTrue(g.ci_line())
        self.assertIn("verdict=land_gate_joined_ci_line was=build reason=always", self.log())

    def test_on_a_calm_mac_that_builds_here_it_stays(self):
        self.fake(CI_RUST_MODE="auto")
        self.assertFalse(g.join_ci_line(".", "main", ["crates/x.rs"], "ok"))

    def test_what_this_mac_could_not_measure_goes_to_the_pool(self):
        self.fake(CI_RUST_MODE="auto", rust_leg=lambda *a: {"verdict": "rust_unmeasured", "detail": "out of time"})
        self.pool_says({"verdict": "pool_pass", "legs": GREEN, "run_url": "u"})
        v = g.rust_verdict(".", ".", ["crates/x.rs"], None, "c" * 40, {"pressure": "ok"})
        self.assertEqual((v["verdict"], v["ci_run_url"], v["local"]["detail"]), ("rust_pass", "u", "out of time"))
        self.assertEqual(self.whole_runs, [])
        self.assertIn("verdict=land_rust_to_pool reason=local_unmeasured", self.log())

    def leg(self, answer, jobs=("test", "e2e")):
        self.pool_says(answer)
        return g.cloud_rust_leg(".", "c" * 40, "always", jobs=jobs)

    def test_each_leg_keeps_its_own_answer(self):
        v = self.leg({"verdict": "pool_fail", "legs": dict(GREEN, e2e={"verdict": "e2e_fail"}), "failing": ["e2e: a"]})
        self.assertEqual((v["verdict"], v["ci_jobs"]["e2e"]["conclusion"]), ("rust_pass", "failure"))
        self.assertEqual(g.ci_e2e_verdict(v, {})["verdict"], "e2e_fail")
        v = self.leg({"verdict": "pool_fail", "legs": {"rust": {"verdict": "rust_fail"}, "e2e": {"verdict": "e2e_pass"}},
                      "failing": ["rust: a::b", "e2e: c"]})
        self.assertEqual((v["verdict"], v["failing"]), ("rust_fail", ["a::b"]))

    def test_no_answer_is_never_a_pass(self):
        for a in ({"verdict": "pool_unmeasured", "legs": GREEN}, {"verdict": "pool_pass"}, {"verdict": "pool_pass", "legs": {"rust": {}}},
                  {"verdict": "pool_fail", "legs": {"rust": {"verdict": "rust_unmeasured"}}}):
            v = self.leg(a)
            self.assertEqual(v["verdict"], "rust_unmeasured", a)
        self.assertEqual(g.ci_e2e_verdict(self.leg({"verdict": "pool_unmeasured", "legs": GREEN}), {})["verdict"], "e2e_unmeasured")

    def test_an_owner_change_nobody_approved_runs_nowhere_else(self):
        g._owner_waits["files"] = True
        self.addCleanup(g._owner_waits.__setitem__, "files", False)
        v = self.leg({"verdict": "pool_pass", "legs": GREEN})
        self.assertEqual((v["verdict"], self.pool_calls, self.whole_runs), ("rust_unmeasured", [], []))
        self.assertIn("owner approves", v["why_unmeasured"])

    def test_rust_yml_only_without_a_pool_and_never_silently(self):
        for bar in ("pool_off", "no_repo", "no_workflow"):
            self.fake(pool_bar=lambda repo, bar=bar: bar)
            g.cloud_rust_leg(".", "c" * 40, "always")
            self.assertIn("verdict=land_rust_yml_run reason=always pool=%s" % bar, self.log())
        self.assertEqual(len(self.whole_runs), 3)
        with open(g.__file__) as f:
            calls = re.findall(r"(?<!def )\bci_rust_leg\(", f.read())
        self.assertEqual(len(calls), 1, "cloud_rust_leg is the only caller")


class Bar(unittest.TestCase):
    def test_what_the_pool_cannot_serve(self):
        self.addCleanup(lambda m=g.POOL_MODE, s=g.sh, c=g.ci_slug: (setattr(g, "POOL_MODE", m), setattr(g, "sh", s), setattr(g, "ci_slug", c)))
        rc = [0]
        g.sh = lambda *a, **k: type("R", (), {"returncode": rc[0]})()
        g.POOL_MODE, g.ci_slug = "auto", lambda r: "o/r"
        self.assertEqual(g.pool_bar("."), "")
        rc[0] = 1
        self.assertEqual(g.pool_bar("."), "no_workflow")
        g.ci_slug = lambda r: ""
        self.assertEqual(g.pool_bar("."), "no_repo")
        g.POOL_MODE = "off"
        self.assertEqual(g.pool_bar("."), "pool_off")


if __name__ == "__main__":
    unittest.main()
