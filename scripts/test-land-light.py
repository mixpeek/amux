#!/usr/bin/env python3
"""The light land route: land-light.yml, scripts/land-runner/light.py and land_gate.light_check.
What did not run is never a pass, and no answer in time sends the land down the old route."""
import copy
import datetime
import json
import os
import re
import subprocess
import sys
import tempfile
import time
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

    def run_check(self, jobs, answer=None, ends_at=100, dispatch=0, push=True, listed_at=2, critical=lambda t: False, check=None, down=lambda t: False, slow=0, jobs_say=None):
        now, calls, ended = [0.0], [], []
        self.addCleanup(setattr, g, "host_critical", g.host_critical)
        self.addCleanup(g._host_read.clear)
        g.host_critical = lambda: ("load 6.10 per core over 5 min", 6.1) if critical(now[0]) else ("", 0.5)
        good = dict(verdict(whole()), **(answer if isinstance(answer, dict) else {}))

        def gh(args):
            calls.append(args)
            if args[-1].endswith("cancel"):
                ended.append(1)
                return 0, "", ""
            if args[0] == "workflow":
                return dispatch, "", "HTTP 422: refused"
            if args[:2] == ["run", "download"]:
                if answer == "lost":
                    return 1, "", "no artifact"
                with open(os.path.join(args[args.index("-D") + 1], "land-verdict.json"), "w") as f:
                    json.dump(good, f)
                return 0, "", ""
            path = args[1]
            if "/jobs" in path and down(now[0]):
                now[0] += slow
                return 1, "", "TLS handshake timeout"
            row = {"id": 7, "head_sha": HEAD, "html_url": "u", "status": "completed" if now[0] >= ends_at or ended else "in_progress"}
            if "/jobs" in path:
                looks.append(now[0])
                # As GitHub answers: a job in the queue has a started_at, the time it was asked for, and no runner.
                said = [dict({"status": s, "runner_name": "GitHub Actions 1"} if now[0] >= t else {"status": "queued", "runner_name": ""},
                             started_at="2026-12-26T22:37:44Z") for s, t in jobs]
                now[0] += slow   # the answer is this old when it is read
                return 0, json.dumps({"jobs": said if jobs_say is None else jobs_say(looks, said)}), ""
            if "/workflows/" in path:
                return 0, json.dumps({"workflow_runs": [row] if now[0] >= listed_at else []}), ""
            return 0, json.dumps(row), ""
        looks = []
        for k, f in {"ci_gh": gh, "ci_push": lambda r, s: (calls.append(["push", s]) or push, "no"), "ci_slug": lambda r: "o/r"}.items():
            self.addCleanup(setattr, g, k, getattr(g, k))
            setattr(g, k, f)
        got = (check or g.light_check)(".", BASE, HEAD, sleep=lambda s: now.__setitem__(0, now[0] + s), clock=lambda: now[0])
        self.assertFalse(push and not any(c[0] == "push" and c[1].startswith(":refs/heads/land-ci/") for c in calls), "the branch is deleted")
        return got, now[0], [c for c in calls if c[-1].endswith("cancel")]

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

    def test_a_rust_land_waits_five_minutes_for_its_machines(self):
        def check(*a, **k):
            return g.hosted_check(*a, "land-hosted.yml", "hosted", g.HOSTED_WAIT_S, start_s=g.HOSTED_START_S, **k)
        self.assertEqual(g.HOSTED_START_S, 300)
        got, t, cancelled = self.run_check([("in_progress", 5), ("in_progress", 280)], ends_at=600, check=check)
        self.assertEqual((got["verdict"], t, cancelled), ("pool_pass", 600, []))
        got, t, cancelled = self.run_check([("in_progress", 5), ("in_progress", 9999)], ends_at=10**6, check=check)
        self.assertEqual((got["verdict"], t, len(cancelled)), ("pool_fallback", 300, 1))
        got, t, _ = self.run_check([("in_progress", 200)], ends_at=200 + g.HOSTED_WAIT_S - 10, check=check)
        self.assertEqual(got["verdict"], "pool_pass", "the wait for a machine is not the check's own time")

    @staticmethod
    def rust(*a, **k):
        return g.hosted_check(*a, "land-hosted.yml", "hosted", g.HOSTED_WAIT_S, start_s=g.HOSTED_START_S, **k)

    def test_a_queued_job_is_not_started_though_github_gives_it_a_start_time(self):
        self.assertFalse(g.has_machine({"status": "queued", "started_at": "2026-12-26T22:37:44Z", "runner_name": ""}))
        self.assertTrue(g.has_machine({"status": "in_progress", "started_at": "2026-12-26T22:37:44Z"}))
        self.assertTrue(g.has_machine({"status": "queued", "runner_name": "GitHub Actions 1000292718"}), "a machine has it")
        got, t, _ = self.run_check([("in_progress", 9999)] * 3, ends_at=10**6, check=self.rust)
        self.assertEqual((got["verdict"], t), ("pool_fallback", 300))

    def test_no_answer_is_not_a_job_that_has_not_started(self):
        got, _, cancelled = self.run_check(self.BOTH, ends_at=700, check=self.rust, down=lambda t: t < 420)
        self.assertEqual((got["verdict"], cancelled), ("pool_pass", []), "GitHub was silent until 420 s, and its jobs ran")
        got, t, cancelled = self.run_check(self.BOTH, ends_at=10**6, check=self.rust, down=lambda t: True)
        self.assertEqual((got["verdict"], t, len(cancelled)), ("pool_fallback", 300 + g.START_UNREAD_S, 1), "and it has an end")
        with open(g.LOG) as f:
            self.assertIn("verdict=land_hosted_check result=start_unread", f.read())

    def test_an_answer_asked_for_before_the_time_was_up_is_old(self):
        got, _, cancelled = self.run_check([("in_progress", 5), ("in_progress", 299)], ends_at=700, check=self.rust, slow=20)
        self.assertEqual((got["verdict"], cancelled), ("pool_pass", []))

    def test_it_looks_once_more_before_it_drops_a_start(self):
        # Every job gets its machine between the last look of the loop and the cancel.
        def say(looks, said):
            return [{"status": "in_progress"}] * 2 if looks[-1] >= 300 and looks.count(looks[-1]) > 1 else said
        got, _, cancelled = self.run_check([("in_progress", 9999)] * 2, ends_at=700, check=self.rust, jobs_say=say)
        self.assertEqual((got["verdict"], cancelled), ("pool_pass", []))

    def test_on_a_critical_host_it_waits_for_its_machines(self):
        late = [("in_progress", 5), ("in_progress", 1200)]
        got, t, cancelled = self.run_check(late, ends_at=1300, critical=lambda t: True)
        self.assertEqual((got["verdict"], t, cancelled), ("pool_pass", 1300, []))
        got, t, _ = self.run_check(late, ends_at=2050, critical=lambda t: True)
        self.assertEqual((got["verdict"], t), ("pool_pass", 2050), "the wait for a machine is not the check's own time")
        got, t, cancelled = self.run_check([], critical=lambda t: True, ends_at=10**6)
        self.assertEqual((got["verdict"], t, len(cancelled)), ("pool_fallback", g.LIGHT_CRITICAL_START_S, 1), "and has an end")
        got, t, _ = self.run_check([], critical=lambda t: t < 300, ends_at=10**6)
        self.assertEqual((got["verdict"], t), ("pool_fallback", 300), "a host that recovers takes it back")
        with open(g.LOG) as f:
            self.assertRegex(f.read(), r"verdict=land_light_waits_host_critical where=hosted load5_per_core=6\.10 ")

    def test_a_request_that_timed_out_and_started_nothing_is_no_answer(self):
        self.addCleanup(g._unsure.clear)
        real = g.ci_dispatch
        self.addCleanup(setattr, g, "ci_dispatch", real)
        g.ci_dispatch = lambda slug, wf, ref, *a: g._unsure.add(ref) or (False, "timed out")
        got, _, cancelled = self.run_check(self.BOTH, listed_at=0)
        self.assertEqual((got["verdict"], len(cancelled)), ("pool_fallback", 1), "a run that shows up late is ended")
        g._unsure.clear()
        g.ci_dispatch = lambda *a: (False, "HTTP 422")
        self.assertEqual(self.run_check(self.BOTH)[2], [])

    def test_no_answer_is_never_a_pass(self):
        for answer in ("lost", {"verdict": "land_unmeasured"}, {"head": BASE}, {"base": HEAD}, {"legs": {}}, {"verdict": None}):
            got, _, _ = self.run_check(self.BOTH, answer)
            self.assertEqual(got["verdict"], "pool_fallback", answer)
        self.assertEqual(self.run_check(self.BOTH, dispatch=1)[0]["verdict"], "pool_fallback")
        self.assertEqual(self.run_check(self.BOTH, push=False)[0]["verdict"], "pool_fallback")
        got, t, cancelled = self.run_check(self.BOTH, ends_at=10**6)
        self.assertEqual((got["verdict"], t, len(cancelled)), ("pool_fallback", g.LIGHT_WAIT_S, 1))


class Cancel(unittest.TestCase):
    """A run nobody waits for is ended, and GitHub says so."""

    def end(self, ends_after, listed=True, answers=True):
        now, posts, d = [0.0], [], tempfile.mkdtemp()

        def gh(args):
            if "POST" in args:
                posts.append((now[0], args[-1].rsplit("/", 1)[1]))
                return 0, "", ""
            if not answers:
                return 1, "", "timed out"
            over = now[0] >= ends_after
            return 0, json.dumps({"id": 7, "status": "completed" if over else "in_progress", "conclusion": "cancelled" if over else None}), ""
        for k, v in {"ci_gh": gh, "LOG": os.path.join(d, "log")}.items():
            self.addCleanup(setattr, g, k, getattr(g, k))
            setattr(g, k, v)
        g.cancel_for_certain("o/r", lambda: {"id": 7} if listed and now[0] >= 10 else {}, {}, sleep=lambda s: now.__setitem__(0, now[0] + s), clock=lambda: now[0])
        with open(g.LOG) as f:
            return posts, now[0], re.search(r"land_hosted_cancel result=(\w+) run=\S+ state=(\w+)", f.read()).groups()

    def test_it_is_read_back(self):
        posts, t, said = self.end(20)
        self.assertEqual((t, said), (20, ("ended", "cancelled")))
        self.assertEqual(posts[0], (10, "cancel"), "one that was listed late is found")

    def test_one_that_does_not_end_is_forced_and_then_named(self):
        posts, t, said = self.end(10**6)
        self.assertEqual((t, said), (g.CANCEL_S, ("not_confirmed", "in_progress")))
        self.assertIn("force-cancel", [p[1] for p in posts])
        self.assertEqual(self.end(0, answers=False)[2], ("not_confirmed", "unread"))
        self.assertEqual(self.end(0, listed=False)[2], ("never_listed", "unread"))


class Dispatch(unittest.TestCase):
    """One land asks for one run, also when GitHub took a request that ended with an error here."""
    REF, LATE = "land-ci/x", (1, "", "Command '['gh', 'workflow']' timed out after 120 seconds")

    def setUp(self):
        self.now, self.asked, self.lists = 0.0, 0, 0
        for k, v in {"LOG": os.path.join(tempfile.mkdtemp(), "log"), "_unsure": set()}.items():
            self.addCleanup(setattr, g, k, getattr(g, k))
            setattr(g, k, v)
        self.addCleanup(setattr, g, "ci_gh", g.ci_gh)

    def github(self, says, starts=None, down=False, **run):
        """`says` answers a request; the run it started is listed from second `starts` on."""
        row = dict({"id": 9, "head_sha": HEAD, "status": "in_progress", "conclusion": None}, **run)

        def gh(args):
            if args[0] == "workflow":
                self.asked += 1
                return says
            self.lists += 1
            self.assertIn("branch=" + self.REF, args[1])
            there = [row] if starts is not None and self.now >= starts else []
            return (1, "", "no route to host") if down else (0, json.dumps({"workflow_runs": there}), "")
        g.ci_gh = gh

    def ask(self):
        ok, why = g.ci_dispatch("o/r", "land.yml", self.REF, HEAD, ("id=x",), sleep=lambda s: setattr(self, "now", self.now + s), clock=lambda: self.now)
        with open(g.LOG) if os.path.exists(g.LOG) else open(os.devnull) as f:
            return ok, why, re.findall(r"land_dispatch_lookup result=(\w+)", f.read())

    def test_a_request_that_worked_or_was_refused_costs_no_look(self):
        self.github((0, "", ""))
        self.assertEqual(self.ask(), (True, "", []))
        self.github((1, "", "could not create workflow dispatch event: HTTP 422: no such ref"), starts=0)
        ok, why, said = self.ask()
        self.assertEqual((ok, said, self.lists), (False, [], 0))
        self.assertIn("HTTP 422", why)

    def test_a_run_it_started_after_all_is_adopted(self):
        self.github(self.LATE, starts=20)
        self.assertEqual(self.ask(), (True, "", ["adopted"]))
        self.assertEqual((self.now, self.asked), (20, 1))
        for other in ({"head_sha": BASE}, {"conclusion": "cancelled", "status": "completed"}):
            self.now = 0.0
            self.github(self.LATE, starts=0, **other)
            self.assertFalse(self.ask()[0], other)

    def test_none_found_and_then_asked_again(self):
        self.github(self.LATE)
        ok, why, said = self.ask()
        self.assertEqual((ok, said, self.now), (False, ["none_found"], g.DISPATCH_LOOK_S))
        self.assertIn("timed out", why)
        self.github((0, "", ""), starts=0)
        self.assertEqual(self.ask()[::2], (True, ["none_found", "adopted"]))
        self.assertEqual(self.asked, 1, "the late run is taken, and no second one is asked for")
        self.github(self.LATE)
        self.ask()
        self.github((0, "", ""))
        n = self.asked
        self.assertTrue(self.ask()[0])
        self.assertEqual(self.asked, n + 1, "GitHub says there is none, so it asks")

    def test_a_list_that_fails_asks_for_nothing_more(self):
        self.github(self.LATE, down=True)
        self.assertEqual(self.ask()[::2], (False, ["listing_failed"]))
        self.github((0, "", ""), down=True)
        ok, why, said = self.ask()
        self.assertEqual((ok, said, self.asked), (False, ["listing_failed"] * 2, 1))
        self.assertIn("may have started", why)


class Fetch(unittest.TestCase):
    """A finished run's verdict is asked for until it is here (2026-12-26: one failed download threw a pass away)."""
    DOWN = (1, "", "TLS handshake timeout")
    SLOW = (1, "", "Command '['gh', 'run']' timed out after 120 seconds")
    NAMES = {"here": '{"artifacts": [{"name": "land-verdict"}]}', "none": '{"artifacts": [{"name": "land-part-a"}]}'}

    def github(self, downloads, listing="here", status="completed"):
        """Answers each download from `downloads`, the last one for ever; "ok" delivers the file."""
        left, calls = list(downloads), []

        def gh(args):
            calls.append(args)
            if args[:2] == ["run", "download"]:
                a = left.pop(0) if len(left) > 1 else left[0]
                if a in ("ok", "empty"):
                    with open(os.path.join(args[args.index("-D") + 1], "land-verdict.json"), "w") as f:
                        f.write(json.dumps(verdict(whole())) if a == "ok" else "")
                    return 0, "", ""
                return a
            if "/artifacts" in args[1]:
                return (0, self.NAMES[listing], "") if listing in self.NAMES else (1, "", "no route to host")
            if "/workflows/" in args[1]:
                return self.DOWN if status is None else (0, json.dumps({"workflow_runs": [
                    {"id": 7, "head_sha": HEAD, "display_title": "land x", "status": status, "html_url": "u"}]}), "")
            return 0, "{}", ""
        for k, f in {"ci_gh": gh, "LOG": os.path.join(tempfile.mkdtemp(), "log")}.items():
            self.addCleanup(setattr, g, k, getattr(g, k))
            setattr(g, k, f)
        return calls

    def fetch(self, *a, **k):
        calls, now = self.github(*a, **k), [0.0]
        v = g.pool_artifact("o/r", 7, sleep=lambda s: now.__setitem__(0, now[0] + s), clock=lambda: now[0])
        with open(g.LOG) if os.path.exists(g.LOG) else open(os.devnull) as f:
            return v, now[0], f.read(), calls

    def test_a_late_file_is_waited_for(self):
        v, t, said, _ = self.fetch(["ok"])
        self.assertEqual((v["verdict"], t, said), ("land_pass", 0, ""), "the first try costs nothing more")
        v, t, said, _ = self.fetch([self.DOWN, self.SLOW, (1, "", "EOF"), "empty", "ok"])
        self.assertEqual(v["verdict"], "land_pass")
        self.assertEqual(re.findall(r"result=(\w+) (?:what=(\w+))?", said),
                         [("retry", "download"), ("retry", "timeout"), ("retry", "download"), ("retry", "unreadable"), ("got", "")])

    def test_it_ends_and_says_what_failed(self):
        for down, listing, what, least, most in ((self.SLOW, "here", "timeout", 600, 640), (self.DOWN, "here", "download", 600, 640),
                                                 (self.DOWN, "down", "listing", 600, 640), (self.DOWN, "none", "missing", 120, 160)):
            v, t, said, _ = self.fetch([down], listing)
            self.assertEqual(v["verdict"], "land_unmeasured")
            self.assertIn(": %s (" % what, v["why"])
            self.assertTrue(least <= t <= most, (what, t))
            self.assertIn("result=gave_up what=%s run=7" % what, said)

    def poll(self, state=None, **k):
        d = tempfile.mkdtemp()
        for sub in ("out", "state", "tick"):
            os.makedirs(os.path.join(d, sub))
        self.addCleanup(setattr, g, "ci_poll_dir", g.ci_poll_dir)
        g.ci_poll_dir = lambda: d
        g._write_json(os.path.join(d, "out", g._ci_key("land-ci/x") + ".json"),
                      {"ref": "land-ci/x", "slug": "o/r", "sha": HEAD, "workflow": "land.yml", "name": "land x", "pid": os.getpid()})
        return lambda t: (g.ci_poll_all(clock=lambda: t), g._ci_read(os.path.join(d, "state", g._ci_key("land-ci/x") + ".json")))[1]

    def test_the_pools_poller_tries_once_a_poll_and_goes_on(self):
        poll, calls = self.poll(), self.github([self.DOWN, self.SLOW, "ok"])
        self.assertIsNone(poll(0)["verdict"])
        self.assertIsNone(poll(60)["verdict"], "no answer yet, which a gate waits through")
        self.assertEqual(poll(120)["verdict"]["verdict"], "land_pass")
        n = len(calls)
        self.assertEqual(poll(180)["verdict"]["verdict"], "land_pass")
        self.assertEqual(len(calls) - n, 1, "what is here is not fetched again")
        self.github([self.DOWN], status=None)
        self.assertEqual(poll(240)["verdict"]["verdict"], "land_pass", "nor lost when GitHub stops answering")

    def test_the_poller_ends_too(self):
        poll = self.poll()
        self.github([self.DOWN])
        got = [poll(t)["verdict"] for t in range(0, 661, 60)]
        self.assertEqual([bool(v) for v in got], [False] * 10 + [True, True])
        self.assertEqual(got[-1]["verdict"], "land_unmeasured")


class Critical(unittest.TestCase):
    """Where a light gate goes when it may not test here, and what counts as critical."""

    def fake(self, **kw):
        for k, v in kw.items():
            self.addCleanup(setattr, g, k, getattr(g, k))
            setattr(g, k, v)

    def route(self, critical, light=True, hosted="pool_fallback", bar="", owner=False):
        went, legs = [], {}
        g._host_read.clear()
        self.addCleanup(g._host_read.clear)
        self.addCleanup(g._owner_waits.__setitem__, "files", False)
        g._owner_waits["files"] = owner
        self.fake(host_critical=lambda: ("load 6.10 per core over 5 min", 6.1) if critical else ("", 0.5), pool_bar=lambda r: bar,
                  light_check=lambda *a: went.append("hosted") or {"verdict": hosted, "why": "a job had not started after 1500s"},
                  pool_wait=lambda *a: went.append("pool") or {"verdict": "pool_pass"})
        return g.light_route(".", BASE, HEAD, light, legs), went, legs

    def test_a_calm_host_tests_here_as_before(self):
        v, went, legs = self.route(False)
        self.assertEqual((v["verdict"], went, legs["light"]["verdict"]), ("pool_fallback", ["hosted"], "light_no_answer"))
        self.assertEqual(self.route(False, light=False)[:2][1], [])

    def test_a_critical_host_sends_it_to_the_pool(self):
        self.assertEqual(self.route(True)[1], ["hosted", "pool"])
        self.assertEqual(self.route(True, light=False)[1], ["pool"], "no server, or the hosted route turned off")
        with open(g.LOG) as f:
            self.assertRegex(f.read(), r"verdict=land_light_waits_host_critical where=pool load5_per_core=6\.10 ")

    def test_an_answer_from_github_stands_whatever_the_host(self):
        for hosted in ("pool_pass", "pool_fail"):
            v, went, _ = self.route(True, hosted=hosted)
            self.assertEqual((v["verdict"], went), (hosted, ["hosted"]))

    def test_with_nowhere_to_go_it_is_unmeasured_and_says_why(self):
        for kw, word in (({"bar": "no_workflow"}, "no_workflow"), ({"owner": True}, "owner approves")):
            v, went, _ = self.route(True, **kw)
            self.assertEqual((v["verdict"], went), ("pool_unmeasured", ["hosted"]))
            self.assertIn(v["verdict"], g.BLOCKING)
            for w in ("load 6.10", "not started", word):
                self.assertIn(w, v["why"])

    def test_load_alone_makes_a_host_critical(self):
        cores, asked = os.cpu_count() or 1, []
        real = os.getloadavg
        self.addCleanup(setattr, os, "getloadavg", real)
        self.addCleanup(g._host_read.clear)
        for k in ("AMUX_LAND_GATE_PRESSURE", "AMUX_HOST_LOAD_CRITICAL", "GITHUB_ACTIONS", "AMUX_LAND_GATE_ONE_BUILD"):
            was = os.environ.pop(k, None)
            self.addCleanup(lambda k=k, was=was: os.environ.pop(k, None) if was is None else os.environ.__setitem__(k, was))

        def read(per, level):
            g._host_read.clear()
            os.getloadavg = lambda: (0.0, per * cores, 0.0)
            self.fake(memory_level=lambda: asked.append(1) or level)
            return bool(g.host_critical()[0])
        cli, which = ["/bin/amux"], g.shutil.which
        self.addCleanup(setattr, g.shutil, "which", which)
        g.shutil.which = lambda n: cli[0]
        self.assertTrue(read(2.6, "ok"))
        self.assertEqual(asked, [], "the command that hangs on a busy host is not needed")
        self.assertTrue(read(0.5, "critical"))
        self.assertFalse(read(2.4, "strained"))
        self.assertTrue(read(0.5, "unmeasured"), "a host too busy to answer is not calm")
        self.assertEqual(len(asked), 3)
        g.host_critical()
        self.assertEqual(len(asked), 3, "one reading serves a minute")
        cli[0] = None
        self.assertFalse(read(0.5, "unmeasured"), "no amux on this machine says nothing about it")
        self.assertEqual(g.host_level(), "unmeasured")
        self.assertTrue(read(2.6, "ok"))
        self.assertEqual(g.host_level(), "critical", "every leg goes by the load too")
        self.assertEqual(g.ci_rust_reason({"pressure": g.host_level()}, None) or g.CI_RUST_MODE, "host_critical" if g.CI_RUST_MODE == "auto" else g.CI_RUST_MODE)
        for k in ("GITHUB_ACTIONS", "AMUX_LAND_GATE_ONE_BUILD"):
            os.environ[k] = {"GITHUB_ACTIONS": "true"}.get(k, "1")
            self.assertFalse(read(9, "critical"), "a runner has nowhere else to send its check: " + k)
            del os.environ[k]
        os.environ["AMUX_LAND_GATE_PRESSURE"] = "ok"
        self.assertFalse(read(9, "critical"), "a pinned reading")

    def test_the_weight_goes_by_the_same_reading(self):
        import land_gate_weight as w
        was = os.environ.pop("AMUX_LAND_GATE_PRESSURE", None)
        self.addCleanup(lambda: was is None or os.environ.__setitem__("AMUX_LAND_GATE_PRESSURE", was))
        real = w._weight
        self.addCleanup(setattr, w, "_weight", real)
        w._weight = lambda files, repo: "build"
        self.fake(CI_RUST_MODE="auto", owner_tier_mode=lambda *a, **k: None, memory_level=lambda: "ok")
        for critical, want in ((("load 6.10 per core over 5 min", 6.1), "ci"), (("", 0.5), "build")):
            self.fake(host_critical=lambda critical=critical: critical)
            self.assertEqual(w.weight(["crates/x.rs"], "."), want)

    def busy_main(self):
        raise g.MainUnasked("it failed here, and whether main fails too is not asked on a critical host (load 6.10)")

    def test_a_leg_that_failed_here_does_not_run_main_on_a_critical_host(self):
        self.fake(nextest=lambda tree, expr: (["srv t::a"], "1 failed", 3.0))
        v = g.rust_leg_run("tree", "x", [], self.busy_main)
        self.assertEqual((v["verdict"], v["failing_here"], v["main_unasked"]), ("rust_unmeasured", ["srv t::a"], True))
        self.fake(checks_selected=lambda f, a: [("one", "x")], catalogue_runs=lambda t: {"one": "false"}, run_check=lambda t, r: (False, "red"))
        v = g.checks_leg("tree", [], set(), self.busy_main)
        self.assertEqual((v["verdict"], v["failing_here"], v["main_unasked"]), ("checks_unmeasured", ["one"], True))
        res = {"expected": 1, "flaky": [], "unexpected": ["[d] a.spec.ts > t"], "errors": {}}
        self.fake(link_node_modules=lambda r, t: True, affected=lambda t, b: {"e2e": {"run": True, "specs": ["a.spec.ts"]}}, ci_line=lambda: False,
                  git=lambda *a, **k: "", e2e_server=lambda t, b: ({}, "prebuilt"), playwright=lambda *a, **k: (res, {}, 1.0))
        v = g.e2e_leg(".", "tree", BASE, self.busy_main)
        self.assertEqual((v["verdict"], v["failing_here"], v["main_unasked"]), ("e2e_unmeasured", res["unexpected"], True))
        for w in ("rust_unmeasured", "checks_unmeasured", "e2e_unmeasured"):
            self.assertIn(w, g.BLOCKING)

    def test_a_script_check_asks_for_main_once(self):
        # The host turned critical between two asks, the refusal left the leg, and no runner was asked (review, 2026-12-26).
        asked = []

        def then_busy():
            asked.append(1)
            return "main" if len(asked) == 1 else self.busy_main()
        self.fake(checks_selected=lambda f, a: [("one", "x")], catalogue_runs=lambda t: {"one": "false"}, run_check=lambda t, r: (False, "red"))
        v = g.checks_leg("tree", [], set(), then_busy)
        self.assertEqual((v["verdict"], v["inherited"], len(asked)), ("checks_pass", ["one"], 1))

    def elsewhere(self, answer, bar="", unasked=("e2e",)):
        asked = []
        self.addCleanup(g._owner_waits.__setitem__, "files", False)
        self.fake(host_critical=lambda: ("load 6.10 per core over 5 min", 6.1), pool_bar=lambda r: bar,
                  pool_wait=lambda *a: asked.append(a) or dict(answer))
        legs = {k: {"verdict": k + "_pass"} for k in ("rust", "e2e", "checks", "push_hooks")}
        for k in unasked:
            legs[k] = {"verdict": k + "_unmeasured", "main_unasked": True, "failing_here": ["a"]}
        g.ask_main_elsewhere(".", BASE, HEAD, legs)
        return legs, asked, sorted(k for k, v in legs.items() if v["verdict"] in g.BLOCKING)

    def test_the_pool_says_whether_main_fails_too(self):
        good = {"verdict": "pool_pass", "legs": {"push_hooks": {"verdict": "push_hooks_pass"}}, "inherited": ["e2e: a"]}
        legs, asked, bad = self.elsewhere(good)
        self.assertEqual((bad, len(asked), legs["e2e"]["failing_here"]), ([], 1, ["a"]))
        self.assertEqual(self.elsewhere({"verdict": "pool_fail", "failing": ["e2e: a"]})[2], ["pool"])
        legs, asked, bad = self.elsewhere({"verdict": "pool_unmeasured", "why": "no runner"})
        self.assertEqual(bad, ["e2e", "pool"], "no answer is not a pass")
        legs, asked, bad = self.elsewhere(good, bar="no_workflow")
        self.assertEqual((bad, asked), (["e2e", "pool"], []))
        for w in ("load 6.10", "main fails", "no_workflow"):
            self.assertIn(w, legs["pool"]["why"])
        legs, asked, bad = self.elsewhere(good, unasked=())
        self.assertEqual((bad, asked, "pool" in legs), ([], [], False), "nothing to ask")
        with open(g.LOG) as f:
            self.assertIn("verdict=land_main_asked_elsewhere legs=e2e result=pool_pass", f.read())


class Server(unittest.TestCase):
    """Main's server: from a run of rust.yml on main, for exactly these Rust files, or none at all."""
    KEY = "ab" * 32

    def run_of(self, **kw):
        return dict({"path": ".github/workflows/rust.yml", "event": "push", "head_branch": "main", "conclusion": "failure",
                     "repository": {"full_name": "o/r"}, "head_repository": {"full_name": "o/r"}}, **kw)

    def test_only_main_supplies_it(self):
        for ok in ({}, {"event": "schedule"}, {"conclusion": None}):
            self.assertEqual(light.refuse_server(self.run_of(**ok), "o/r"), "", ok)
        for bad in ({"path": ".github/workflows/land-light.yml"}, {"event": "workflow_dispatch"}, {"event": "pull_request"},
                    {"head_branch": "land-ci/x"}, {"head_repository": {"full_name": "fork/r"}}, {"repository": None}):
            self.assertNotEqual(light.refuse_server(self.run_of(**bad), "o/r"), "", bad)
        self.assertNotEqual(light.refuse_server({}, "o/r"), "")

    NOON = 1798286400   # 2026-12-26T12:00:00Z, the land's base

    def find(self, exact=(), runs=(), key=None):
        """find_server over a GitHub of dicts. A run is (id, hours before the base, keeps a server, record changes)."""
        asked, rows = [], {}
        for i, h, keeps, kw in runs:
            at = datetime.datetime.fromtimestamp(self.NOON - h * 3600, datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
            rows[str(i)] = dict(self.run_of(head_commit={"timestamp": at}, status="completed"), id=i, head_sha="%040d" % i, keeps=keeps, **kw)

        def ask(path):
            asked.append(path)
            tail = path.split("/actions/")[1]
            if tail.startswith("artifacts?"):
                return {"artifacts": [{"expired": gone, "workflow_run": {"id": i}} for i, gone in exact]}
            if tail.startswith("workflows/"):
                return {"workflow_runs": list(rows.values())}
            run = rows.get(tail.split("/")[1].split("?")[0], {})
            if "/artifacts" in tail:
                return {"artifacts": [{"name": "nextest-archive"}] + ([{"name": "main-server-" + "0" * 64}] if run.get("keeps") else [])}
            return run
        run, why = light.find_server("o/r", self.KEY if key is None else key, ask, str(self.NOON))
        return (str(run.get("id") or ""), why), asked

    A, B, C = (1, 2.9, True, {}), (2, 2, True, {}), (3, 1, True, {})

    def test_an_exact_server_comes_first_whatever_its_age(self):
        (got, why), asked = self.find([(3, True), (1, False)], [(1, 20, True, {}), self.B, self.C])
        self.assertEqual((got, why), ("1", ""), "the expired one is passed over")
        self.assertIn("name=main-server-%s&" % self.KEY, asked[0])

    def test_then_the_newest_by_commit_time_that_main_made(self):
        branch = (9, 0, True, {"head_branch": "land-ci/x"})
        dispatched = (8, 0.1, True, {"event": "workflow_dispatch"})
        unbuilt = (7, 0.2, False, {})
        for order in ([self.A, self.C, self.B, branch, dispatched, unbuilt], [unbuilt, dispatched, branch, self.B, self.C, self.A]):
            self.assertEqual(self.find((), order)[0], ("3", ""))
        self.assertEqual(self.find([(9, False)], [branch, self.A])[0], ("1", ""), "a branch's artifact of the right name is passed over")
        self.assertEqual(self.find((), [self.A], key="none")[0], ("1", ""), "Rust files with no key have no exact server")

    def test_a_run_that_is_not_over_may_keep_one_already(self):
        waits = (6, 0.1, False, {"status": "pending"})
        for state in ({"status": "queued", "conclusion": None}, {"status": "in_progress", "conclusion": None}, {"conclusion": "cancelled"}):
            self.assertEqual(self.find((), [waits, (4, 0.5, True, state), self.C])[0], ("4", ""), state)
        self.assertNotIn("runs/6/artifacts", " ".join(self.find((), [waits, self.C])[1]))

    def test_none_more_than_three_hours_behind(self):
        self.assertEqual(self.find((), [(1, 3.0, True, {})])[0][0], "1")
        for runs in ([(1, 3.1, True, {})], [(2, 1, False, {}), (1, 4, True, {})]):
            got, why = self.find((), runs)[0]
            self.assertEqual(got, "")
            self.assertIn("hours behind", why)
        self.assertEqual(self.find()[0], ("", "no run on main keeps a server"))
        for record in ({}, {"head_commit": None}, {"head_commit": {"timestamp": "soon"}}):
            self.assertIsNone(light.hours_behind(record, "5"), "a record that does not say is not new enough")

    def test_the_job_chooses_and_judges_the_run_itself(self):
        import subprocess
        for k in ("SERVER", "ask_github", "subprocess"):
            self.addCleanup(setattr, light, k, getattr(light, k))
        self.addCleanup(os.environ.pop, "GITHUB_REPOSITORY", None)
        os.environ["GITHUB_REPOSITORY"] = "o/r"

        def job(kept, **kw):
            light.SERVER = os.path.join(tempfile.mkdtemp(), "amux-server")
            rec = dict(self.run_of(id=5, status="completed", head_sha="d" * 40, head_commit={"timestamp": "2026-12-26T10:00:00Z"}), **kw)

            def ask(path):
                if "/actions/artifacts?name=" in path:
                    return {"artifacts": [{"workflow_run": {"id": 5}}] if kept == path.split("name=")[1].split("&")[0] else []}
                return {"workflow_runs": [rec]} if "/workflows/" in path else {"artifacts": [{"name": kept}] if kept else []} if "/artifacts" in path else rec

            def run(cmd, **k):
                self.assertEqual(cmd[:4], ["gh", "run", "download", "5"])
                open(light.SERVER, "w").close()
                return subprocess.CompletedProcess(cmd, 0, "", "")
            light.ask_github, light.subprocess = ask, type("S", (), {"run": staticmethod(run)})
            light.get_server(self.KEY, str(self.NOON))
            return light.server_note() if os.path.exists(light.SERVER) else None
        other, old = "main-server-" + "0" * 64, {"head_commit": {"timestamp": "2026-12-26T06:00:00Z"}}
        self.assertEqual(job(other), {"exact": False, "commit": "d" * 40, "hours_behind": 2.0, "source": "run 5"})
        self.assertIsNone(job(other, **old), "six hours behind")
        self.assertTrue(job("main-server-" + self.KEY, **old)["exact"], "an exact one of any age")
        self.assertIsNone(job(other, head_branch="land-ci/x"))
        self.assertIsNone(job("main-server-" + self.KEY, event="workflow_dispatch"), "a branch's artifact of the right name")
        self.assertIsNone(job(""))

    def lookup(self, found=None, rc=0, took=0.0):
        """land_gate's lookup against a GitHub that answers `found` after `took` seconds."""
        asked = []

        def newest(slug, ask):
            time.sleep(took)
            ask("x")
            return found or {}
        d = tempfile.mkdtemp()
        for m, k, v in ((g, "ci_poll_dir", lambda: d), (g, "ci_slug", lambda r: "o/r"), (g, "ci_gh", lambda a: (asked.append(a) or rc, "{}", "")),
                        (g, "git", lambda *a, **k: str(self.NOON)), (light, "newest_server", newest), (g, "_light_lookup", {"thread": None})):
            self.addCleanup(setattr, m, k, getattr(m, k))
            setattr(m, k, v)
        return asked

    def kept(self, hours, age_s=0):
        at = datetime.datetime.fromtimestamp(self.NOON - hours * 3600, datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        return {"at": time.time() - age_s, "id": 7, "run": 7, "head_sha": "d" * 40, "head_commit": {"timestamp": at}}

    def test_one_lookup_answers_every_light_land(self):
        asked = self.lookup(self.kept(1))
        g.light_server_start(".")
        self.assertEqual(g.light_server(".", "b"), "")
        for _ in range(3):
            g._light_lookup["thread"] = None
            g.light_server_start(".")
            self.assertIsNone(g._light_lookup["thread"], "a fresh file starts no lookup")
            self.assertEqual(g.light_server(".", "b"), "")
        g.light_server_refresh(".")
        self.assertEqual(len(asked), 1, "nor does a gate that waited for another's lookup ask again")

    def test_what_the_file_says_decides(self):
        self.lookup()
        self.assertIn("not known", g.light_server(".", "b"), "no file")
        for x, want in ((self.kept(1), ""), (self.kept(2.9, 3000), ""), (self.kept(3.1), "3.1 hours behind"), (self.kept(1, 3700), "not known"),
                        (dict(self.kept(1), run=None), "no run on main"), (dict(self.kept(1), head_commit={}), "None hours")):
            g._write_json(g.light_server_file(), x)
            got = g.light_server(".", "b")
            self.assertTrue(got == "" if want == "" else want in got, (x, got))
        with open(g.light_server_file(), "w") as f:
            f.write("{")
        self.assertIn("not known", g.light_server(".", "b"), "an unreadable file")

    def test_a_slow_lookup_is_not_waited_for(self):
        self.lookup(self.kept(1), took=1.5)   # wait_s=0.1 leaves git its one second
        g._write_json(g.light_server_file(), self.kept(2, 1000))
        t = time.time()
        g.light_server_start(".")
        self.assertEqual(g.light_server(".", "b", wait_s=0.1), "", "the last answer serves")
        self.assertLess(time.time() - t, 1.2)
        g._light_lookup["thread"].join()
        self.assertLessEqual(g.LIGHT_SERVER_WAIT_S, 10)

    def test_the_bound_covers_git_too(self):
        self.lookup()
        g._write_json(g.light_server_file(), self.kept(1))
        given = []

        def slow(*a, timeout=120, **k):
            given.append(timeout)
            raise subprocess.TimeoutExpired("git", timeout)
        g.git = slow
        self.assertIn("in time", g.light_server(".", "b"))
        self.assertLessEqual(given[0], g.LIGHT_SERVER_WAIT_S)

    def test_github_not_answering_is_not_none(self):
        self.lookup(rc=1)
        old = self.kept(1, 1000)
        g._write_json(g.light_server_file(), old)
        g.light_server_refresh(".")
        with open(g.light_server_file()) as f:
            self.assertEqual(json.load(f), old, "the last answer stays")

    def test_no_server_is_no_answer_only_when_a_browser_test_needs_one(self):
        class Gate:
            def __init__(self, sel, node=True):
                self.affected, self.link_node_modules = (lambda t, b: sel), (lambda r, t: node)
        says = lambda *a: light.without_a_server(Gate(*a), "b")["verdict"]
        self.assertEqual(says({"e2e": {"run": False}}), "e2e_not_affected")
        for unsure in (({"e2e": {"run": True}},), (None,), ({"e2e": {"run": False}}, False)):
            self.assertEqual(says(*unsure), "e2e_unmeasured", unsure)
        ps = whole()
        ps[5].update(leg=light.without_a_server(Gate({"e2e": {"run": False}}), "b"), population=[], ran=[])
        self.assertEqual(verdict(ps)["verdict"], "land_pass")
        with open(light.__file__) as f:
            self.assertIn("without_a_server(g, base) if not restored", f.read(), "the browser part asks it")

    def test_an_old_server_can_pass_a_change_and_never_block_it(self):
        old, own = {"exact": False, "commit": "d" * 40}, {"exact": True, "commit": "d" * 40}
        red = {"verdict": "e2e_fail", "failing": ["[desktop] a"]}
        self.assertEqual(light.only_a_pass_counts(red, own), red)
        got = light.only_a_pass_counts(red, old)
        self.assertEqual((got["verdict"], got["failing"]), ("e2e_unmeasured", []))
        self.assertIn("dddddddddddd", got["why_unmeasured"])
        self.assertIn("[desktop] a", got["why_unmeasured"])
        ps = whole()
        ps[5].update(leg=got, main_server=old)
        self.assertEqual((verdict(ps)["verdict"]), "land_unmeasured")
        ps[5].update(leg=light.only_a_pass_counts({"verdict": "e2e_pass"}, old))
        v = verdict(ps)
        self.assertEqual((v["verdict"], v["legs"]["e2e"]["parts"][0]["main_server"]), ("land_pass", old), "and the verdict names it")

    def test_a_server_nobody_vouches_for_is_not_exact(self):
        self.addCleanup(setattr, light, "SERVER", light.SERVER)
        light.SERVER = os.path.join(tempfile.mkdtemp(), "amux-server")
        self.assertFalse(light.server_note()["exact"])

    def test_rust_yml_keeps_it_on_main_alone(self):
        with open(os.path.join(ROOT, ".github/workflows/rust.yml")) as f:
            job = yaml.safe_load(f)["jobs"]["server-bin"]
        step = next(s for s in job["steps"] if str((s.get("with") or {}).get("name", "")).startswith(light.SERVER_ARTIFACT))
        self.assertIn("github.ref == 'refs/heads/main'", step["if"])
        self.assertEqual(step["with"]["path"], "target/debug/amux-server")


class Probe(unittest.TestCase):
    """The mark that shows whose files a server sends has to survive what the server does to a file."""

    def test_the_mark_is_a_rule_with_its_own_name(self):
        (rule, name), (_, other) = light.probe_rule(), light.probe_rule()
        self.assertNotEqual(name, other)
        slim = re.sub(r"\s+", " ", re.sub(r"/\*.*?\*/", "", rule, flags=re.S))
        self.assertIn(name, slim, "asset_slim.rs drops comments")
        self.assertRegex(slim.strip(), r"^\.%s \{ [a-z]+: [^;]+; \}$" % name)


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
        self.assertEqual(self.doc["permissions"], {"contents": "read", "actions": "read"})
        self.assertNotIn("inputs.server_run", self.text, "the job does not take the gate's word for a run")
        self.assertNotIn("restore-keys", self.text, "the cache is asked for the exact server alone")
        self.assertEqual([s.get("name") for s in self.job["steps"] if "GH_TOKEN" in (s.get("env") or {})], ["Main's server, from the cache or from a run on main that keeps one"])
        self.assertEqual((list(self.doc["jobs"]), self.job["runs-on"]), (["part"], "ubuntu-24.04"))
        self.assertNotIn("permissions", self.job)
        self.assertNotIn("secrets.", self.text)
        uses = [s["uses"] for s in self.job["steps"] if "uses" in s]
        self.assertFalse([u for u in uses if len(u.split("@")[1]) != 40], "actions are pinned to a commit")
        self.assertEqual([u.split("@")[0] for u in uses if "cache" in u], ["actions/cache/restore"], "it saves no cache")

    def test_a_report_that_is_not_there_yet_is_asked_for_again(self):
        for name in ("land-light.yml", "land-hosted.yml"):
            with open(os.path.join(ROOT, ".github/workflows", name)) as f:
                steps = yaml.safe_load(f)["jobs"]["part"]["steps"]
            first, again = [s for s in steps if "download-artifact" in s.get("uses", "")]
            self.assertEqual((first["id"], first["continue-on-error"], again["if"], again["with"]),
                             ("reports", True, "steps.reports.outcome == 'failure'", first["with"]), name)

    def test_no_input_is_pasted_into_a_script(self):
        for s in self.job["steps"]:
            self.assertNotIn("inputs.", s.get("run", ""), s.get("name"))

    def test_the_two_jobs_name_every_part_once(self):
        parts = [p for m in self.job["strategy"]["matrix"]["include"] for p in m["parts"].split()]
        legs = [light.parse_part(p) for p in parts]
        self.assertEqual({l[0] for l in legs}, set(light.NEEDS) - set(light.RUST))
        ps = [part(p, {"verdict": "checks_none" if p == "checks" else "e2e_pass" if p == "e2e" else "push_hooks_pass"}, [], []) for p in parts]
        self.assertEqual(verdict(copy.deepcopy(ps))["verdict"], "land_pass")


if __name__ == "__main__":
    unittest.main()
