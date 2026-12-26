#!/usr/bin/env python3
"""The light land route: land-light.yml, scripts/land-runner/light.py and land_gate.light_check.
What did not run is never a pass, and no answer in time sends the land down the old route."""
import copy
import json
import os
import subprocess
import sys
import tempfile
import unittest

import yaml

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path[:0] = [os.path.join(ROOT, "scripts"), os.path.join(ROOT, "scripts", "land-runner")]
import land_gate as g  # noqa: E402
import light  # noqa: E402

BASE, HEAD = "a" * 40, "b" * 40
g.LOG = os.path.join(tempfile.mkdtemp(), "land.log")


def part(name, leg, population, ran, job="a", **kw):
    return dict({"id": "x", "base": BASE, "head": HEAD, "job": job, "part": name, "population": population, "ran": ran, "leg": leg}, **kw)


def whole():
    hooks = {"verdict": "push_hooks_pass"}
    return [part("checks", {"verdict": "checks_none"}, [], []),
            part("hooks.guard", hooks, ["hooks.guard"], ["hooks.guard"]),
            part("hooks.spa", hooks, ["hooks.spa"], ["hooks.spa"], "b"),
            part("hooks.scripts:1/2", hooks, ["t1", "t2"], ["t2"]),
            part("hooks.scripts:2/2", hooks, ["t1", "t2"], ["t1"], "b"),
            part("e2e", {"verdict": "e2e_pass", "flaky": ["f"]}, ["s1", "s2"], ["s1", "s2"], "b")]


def verdict(parts):
    return light.collect(parts, "x", BASE, HEAD)


class Collect(unittest.TestCase):
    def test_everything_ran_and_passed(self):
        v = verdict(whole())
        self.assertEqual((v["verdict"], v["blocked_by"]), ("land_pass", []))
        self.assertTrue(g.pool_legs_pass(v), "the gate reads the same legs from it")
        self.assertEqual(v["flaky"], [{"leg": "e2e", "test": "f"}])

    def test_any_missing_part_is_unmeasured(self):
        for i, p in enumerate(whole()):
            left = whole()
            del left[i]
            v = verdict(left)
            self.assertEqual(v["verdict"], "land_unmeasured", p["part"])
            self.assertFalse(g.pool_legs_pass(v), p["part"])
        self.assertEqual(verdict([])["verdict"], "land_unmeasured")

    def test_a_test_selected_and_not_run_is_unmeasured(self):
        for i in (3, 5):
            ps = whole()
            ps[i]["ran"] = ps[i]["ran"][1:]
            v = verdict(ps)
            self.assertEqual(v["verdict"], "land_unmeasured")
            self.assertIn("selected and not run", " ".join(v["failing"]))

    def test_slices_must_agree_and_be_complete(self):
        ps = whole()
        ps[4]["population"] = ["t1"]
        self.assertIn("do not agree", " ".join(verdict(ps)["failing"]))
        ps = whole()
        ps[4]["part"] = "hooks.scripts:1/2"
        self.assertEqual(verdict(ps)["verdict"], "land_unmeasured")

    def test_a_report_for_another_change_is_refused(self):
        for k in ("id", "base", "head"):
            ps = whole()
            ps[0][k] = "c" * 40
            v = verdict(ps)
            self.assertEqual(v["verdict"], "land_unmeasured", k)
            self.assertIn("another check", " ".join(v["failing"]))

    def test_no_verdict_word_but_a_pass_passes(self):
        for i in range(6):
            for word in ("rust_unmeasured", "part_unmeasured", "e2e_unmeasured", "", None, "e2e_via_ci", "anything"):
                ps = whole()
                ps[i]["leg"] = {"verdict": word}
                self.assertEqual(verdict(ps)["verdict"], "land_unmeasured", (ps[i]["part"], word))

    def test_a_red_part_is_a_red_land_and_says_why(self):
        ps = whole()
        ps[5]["leg"] = {"verdict": "e2e_fail", "failing": ["[desktop] a"], "errors": {"[desktop] a": "no button"}}
        v = verdict(ps)
        self.assertEqual((v["verdict"], v["blocked_by"], v["failing"]), ("land_fail", ["e2e"], ["e2e: [desktop] a"]))
        self.assertIn("no button", v["legs"]["e2e"]["detail"])
        del ps[0]
        self.assertEqual(verdict(ps)["verdict"], "land_fail", "a red outranks a part that is missing")

    def test_a_part_name_is_checked(self):
        for bad in ("e2e:0/2", "e2e:3/2", "checks:1/2", "hooks", "rust", "e2e:1/2 ", ""):
            self.assertRaises(ValueError, light.parse_part, bad)

    def test_the_job_that_ends_first_writes_no_verdict(self):
        with tempfile.TemporaryDirectory() as d:
            def end(parts):
                for f in os.listdir(d):
                    os.unlink(os.path.join(d, f))
                for n, p in enumerate(parts):
                    with open(os.path.join(d, "%s%d.json" % (p["job"], n)), "w") as f:
                        json.dump(p, f)
                r = subprocess.run([sys.executable, light.__file__, "collect", "--id", "x", "--base", BASE, "--head", HEAD, "--jobs", "2",
                                    "--dir", d, "--out", d + "/v"], capture_output=True, text=True)
                return r.returncode, os.path.exists(d + "/v")
            self.assertEqual(end([p for p in whole() if p["job"] == "a"]), (0, False))
            self.assertEqual(end(whole()), (0, True))


class Divide(unittest.TestCase):
    def test_every_test_goes_to_exactly_one_machine(self):
        tests = ["t%d" % i for i in range(12)]
        for n in (1, 2, 3):
            got = light.divide(tests, {"t3": 97, "t5": 41}, n)
            self.assertEqual((len(got), sorted(x for l in got for x in l)), (n, sorted(tests)))
            self.assertEqual(got, light.divide(tests[::-1], {"t3": 97, "t5": 41}, n), "both machines work out the same division")
        self.assertEqual(light.divide([], {}, 2), [[], []])

    def test_the_gates_own_runner_runs_the_slice_and_reports_it(self):
        at = "loader.exec_module(m)\n"
        self.assertEqual(g._PUSH_HOOKS_RUNNER.count(at), 1)
        with tempfile.TemporaryDirectory() as d:
            with open(d + "/hook", "w") as f:
                f.write("_SCRIPT_TESTS_MAX = 3\n_SCRIPT_TESTS_AT_ONCE = 1\nran = []\n"
                        "def _script_tests_for(sha, touched): return ['a', 'b', 'c', 'd'], 9\n"
                        "def _script_tests_gate(refs):\n    print('RAN', _script_tests_for('s', [])[0])\n    return 0\n")
            seen = []
            for i in (1, 2):
                src = g._PUSH_HOOKS_RUNNER.replace(at, at + light.SLICE_SCRIPTS % (light.HERE, i, 2, d + "/told", {}))
                r = subprocess.run([sys.executable, "-c", src, d + "/hook", HEAD, BASE, "[]", "_script_tests_gate"], capture_output=True, text=True)
                self.assertIn('PUSH_HOOKS {"_script_tests_gate": "pass"}', r.stdout, r.stderr)
                with open(d + "/told") as f:
                    told = json.load(f)
                self.assertEqual((told["population"], told["over_the_limit"]), (["a", "b", "c"], ["d"]))
                self.assertIn("RAN %s" % told["ran"], r.stdout)
                seen += told["ran"]
            self.assertEqual(sorted(seen), ["a", "b", "c"])


class Light(unittest.TestCase):
    def test_a_change_that_needs_rust_is_not_measured_here(self):
        self.assertIn("Rust tests", light.needs_rust(g, ROOT, ["crates/amux-server/src/api/pages.rs"]))
        self.assertNotEqual(light.needs_rust(g, ROOT, ["Cargo.lock"]), "")
        self.assertEqual(light.needs_rust(g, ROOT, ["e2e/peek-links.test.mjs"]), "")

    def test_the_route_is_on_until_turned_off_and_only_for_light_gates(self):
        real, home = g.sh, g.SCOPE_HOME
        self.addCleanup(lambda: (setattr(g, "sh", real), setattr(g, "SCOPE_HOME", home)))
        g.SCOPE_HOME, rc = tempfile.mkdtemp(), [0]
        g.sh = lambda *a, **k: subprocess.CompletedProcess(a, rc[0], "", "")
        tiers = g.parse_tiers("[owner]\nboundaries.toml\n")

        def on(files=("e2e/a.spec.ts",), owner=None, **env):
            for k in (g.LIGHT_KEY, "AMUX_LAND_GATE_WEIGHT"):
                os.environ.pop(k, None)
            os.environ.update(env)
            return g.light_hosted(".", tiers, list(files), owner)
        self.addCleanup(on)
        yes = {g.LIGHT_KEY: "1", "AMUX_LAND_GATE_WEIGHT": "light"}
        self.assertTrue(on(AMUX_LAND_GATE_WEIGHT="light"), "on with nothing set")
        self.assertTrue(on(**yes))
        for w in ("ci", "build", ""):
            self.assertFalse(on(**dict(yes, AMUX_LAND_GATE_WEIGHT=w)), w)
        self.assertFalse(on([".github/workflows/land-light.yml"], **yes), "a change does not pick its own judge")
        self.assertFalse(on(["boundaries.toml"], {"verdict": "owner_pending"}, **yes))
        self.assertTrue(on(["boundaries.toml"], {"verdict": "owner_approved"}, **yes))
        rc[0] = 1
        self.assertFalse(on(**yes), "main has no such workflow")
        rc[0] = 0
        with open(os.path.join(g.SCOPE_HOME, "amux.env"), "w") as f:
            f.write("%s=0\n" % g.LIGHT_KEY)
        self.assertFalse(on(AMUX_LAND_GATE_WEIGHT="light"), "turned off in the Scope tab at global level")
        self.assertTrue(on(**yes), "the environment wins")


class Check(unittest.TestCase):
    """light_check against a GitHub made of dicts, on a clock that only sleep moves."""

    def run_check(self, jobs, answer=None, ends_at=100, dispatch=0, push=True, listed_at=2):
        now, calls = [0.0], []
        good = dict(verdict(whole()), **(answer if isinstance(answer, dict) else {}))

        def gh(args):
            calls.append(args)
            if args[0] == "workflow":
                return dispatch, "", "refused"
            if args[:2] == ["run", "download"]:
                if answer == "lost":
                    return 1, "", "no artifact"
                with open(os.path.join(args[args.index("-D") + 1], "land-verdict.json"), "w") as f:
                    json.dump(good, f)
                return 0, "", ""
            if args[:2] == ["run", "cancel"]:
                return 0, "", ""
            path = args[1]
            row = {"id": 7, "head_sha": HEAD, "html_url": "u", "status": "completed" if now[0] >= ends_at else "in_progress"}
            if "/jobs" in path:
                return 0, json.dumps({"jobs": [{"status": s if now[0] >= t else "queued"} for s, t in jobs]}), ""
            if "/workflows/" in path:
                return 0, json.dumps({"workflow_runs": [row] if now[0] >= listed_at else []}), ""
            return 0, json.dumps(row), ""
        for k, f in {"ci_gh": gh, "ci_push": lambda r, s: (calls.append(["push", s]) or push, "no"), "ci_slug": lambda r: "o/r"}.items():
            self.addCleanup(setattr, g, k, getattr(g, k))
            setattr(g, k, f)
        got = g.light_check(".", BASE, HEAD, sleep=lambda s: now.__setitem__(0, now[0] + s), clock=lambda: now[0])
        self.assertFalse(push and not any(c[0] == "push" and c[1].startswith(":refs/heads/land-ci/") for c in calls), "the branch is deleted")
        return got, now[0], [c for c in calls if c[:2] == ["run", "cancel"]]

    BOTH = [("in_progress", 5), ("in_progress", 9)]

    def test_a_pass_is_a_pass_and_the_push_checks_are_not_run_again(self):
        got, _, cancelled = self.run_check(self.BOTH)
        self.assertEqual((got["verdict"], cancelled), ("pool_pass", []))
        self.assertEqual(g.pool_side(got)["push_hooks"]["verdict"], "push_hooks_pass")

    def test_a_red_is_a_red(self):
        got, _, _ = self.run_check(self.BOTH, {"verdict": "land_fail", "failing": ["e2e: a"]})
        self.assertEqual((got["verdict"], got["failing"]), ("pool_fail", ["e2e: a"]))

    def test_one_job_still_waiting_at_45_s_sends_the_land_down_the_old_route(self):
        for jobs in ([("in_progress", 5), ("in_progress", 400)], [("in_progress", 400)] * 2, []):
            got, t, cancelled = self.run_check(jobs, ends_at=900)
            self.assertEqual((got["verdict"], t, len(cancelled)), ("pool_fallback", 45, 1), jobs)
        with open(g.LOG) as f:
            self.assertIn("verdict=land_light_check result=not_started", f.read())
        got, _, _ = self.run_check([], listed_at=9999)
        self.assertEqual(got["verdict"], "pool_fallback", "a run GitHub never listed")

    def test_no_answer_is_never_a_pass(self):
        for answer in ("lost", {"verdict": "land_unmeasured"}, {"head": BASE}, {"base": HEAD}, {"legs": {}}, {"verdict": None}):
            got, _, _ = self.run_check(self.BOTH, answer)
            self.assertEqual(got["verdict"], "pool_fallback", answer)
        self.assertEqual(self.run_check(self.BOTH, dispatch=1)[0]["verdict"], "pool_fallback")
        self.assertEqual(self.run_check(self.BOTH, push=False)[0]["verdict"], "pool_fallback")
        got, t, cancelled = self.run_check(self.BOTH, ends_at=10**6)
        self.assertEqual((got["verdict"], t, len(cancelled)), ("pool_fallback", g.LIGHT_WAIT_S, 1))


class Workflow(unittest.TestCase):
    """A land's code is unlanded: it gets a token that reads, a machine nobody keeps, and no way to leave
    anything for a later run."""

    def setUp(self):
        with open(os.path.join(ROOT, ".github/workflows/land-light.yml")) as f:
            self.text = f.read()
        self.doc = yaml.safe_load(self.text)
        self.job = self.doc["jobs"]["part"]

    def test_what_it_may_do(self):
        self.assertEqual(list(self.doc[True]), ["workflow_dispatch"])
        self.assertEqual(self.doc["permissions"], {"contents": "read"})
        self.assertEqual((list(self.doc["jobs"]), self.job["runs-on"]), (["part"], "ubuntu-24.04"))
        self.assertNotIn("permissions", self.job)
        self.assertNotIn("secrets.", self.text)
        uses = [s["uses"] for s in self.job["steps"] if "uses" in s]
        self.assertFalse([u for u in uses if len(u.split("@")[1]) != 40], "actions are pinned to a commit")
        self.assertEqual([u.split("@")[0] for u in uses if "cache" in u], ["actions/cache/restore"], "it saves no cache")

    def test_no_input_is_pasted_into_a_script(self):
        for s in self.job["steps"]:
            self.assertNotIn("inputs.", s.get("run", ""), s.get("name"))

    def test_the_two_jobs_name_every_part_once(self):
        parts = [p for m in self.job["strategy"]["matrix"]["include"] for p in m["parts"].split()]
        legs = [light.parse_part(p) for p in parts]
        self.assertEqual({l[0] for l in legs}, set(light.NEEDS))
        ps = [part(p, {"verdict": "checks_none" if p == "checks" else "e2e_pass" if p == "e2e" else "push_hooks_pass"}, [], []) for p in parts]
        self.assertEqual(verdict(copy.deepcopy(ps))["verdict"], "land_pass")


if __name__ == "__main__":
    unittest.main()
