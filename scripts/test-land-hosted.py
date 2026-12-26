#!/usr/bin/env python3
"""A Rust land on hosted machines: it runs once, only from a build main made, and what did not run or did
not fit in memory is never a pass and never the change's failure."""
import json
import os
import sys
import tempfile
import unittest

import yaml

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path[:0] = [os.path.join(ROOT, "scripts"), os.path.join(ROOT, "scripts", "land-runner")]
import land_gate as g  # noqa: E402
import light  # noqa: E402

BASE, HEAD, MAIN = "a" * 40, "b" * 40, "c" * 40
UNIT, REST = "(package(=s) & kind(lib))", "(package(=s) & binary(=t))"


def part(name, leg, population, ran, job):
    return {"id": "x", "base": BASE, "head": HEAD, "job": job, "part": name, "population": population, "ran": ran, "leg": leg}


def whole():
    hooks, both = {"verdict": "push_hooks_pass"}, [UNIT, REST]
    return [part("rust.unit", {"verdict": "rust_pass", "summary": "9 passed"}, both, [UNIT], "u"),
            part("rust.rest", {"verdict": "rust_pass"}, both, [REST], "r"),
            part("e2e", {"verdict": "e2e_pass"}, ["s"], ["s"], "r"),
            part("checks", {"verdict": "checks_none"}, [], [], "c"),
            part("hooks.guard", hooks, ["hooks.guard"], ["hooks.guard"], "c"),
            part("hooks.spa", hooks, ["hooks.spa"], ["hooks.spa"], "c"),
            part("hooks.scripts", hooks, ["t"], ["t"], "c")]


def verdict(parts, rust=True):
    return light.collect(parts, "x", BASE, HEAD, rust)


class Collect(unittest.TestCase):
    def test_both_halves_ran_and_passed(self):
        v = verdict(whole())
        self.assertEqual((v["verdict"], v["legs"]["rust"]["verdict"], v["legs"]["rust"]["summary"]), ("land_pass", "rust_pass", "9 passed"))
        self.assertTrue(g.pool_legs_pass(v))

    def test_a_half_that_is_missing_short_or_doubled_is_unmeasured(self):
        def without(i):
            ps = whole()
            del ps[i]
            return ps
        short, doubled, differ = whole(), whole(), whole()
        short[1]["ran"] = []
        doubled[1]["part"] = "rust.unit"
        differ[1]["population"] = [REST]
        for ps in [without(i) for i in range(7)] + [short, doubled, differ]:
            v = verdict(ps)
            self.assertEqual(v["verdict"], "land_unmeasured", v["failing"])
            self.assertFalse(g.pool_legs_pass(v))

    def test_a_check_that_needs_rust_never_passes_as_a_light_one(self):
        ps = [p for p in whole() if not p["part"].startswith("rust")]
        self.assertEqual(verdict(ps)["verdict"], "land_unmeasured")

    def test_no_rust_tests_is_a_pass_only_when_both_halves_say_so(self):
        ps = whole()
        for p in ps[:2]:
            p.update(population=[], ran=[], leg={"verdict": "rust_not_affected"})
        self.assertEqual(verdict(ps)["verdict"], "land_pass")
        ps[1]["leg"] = {"verdict": "rust_unmeasured"}
        self.assertEqual(verdict(ps)["verdict"], "land_unmeasured")

    def test_red(self):
        ps = whole()
        ps[1]["leg"] = {"verdict": "rust_fail", "failing": ["s::t a"]}
        self.assertEqual((verdict(ps)["verdict"], verdict(ps)["failing"]), ("land_fail", ["rust: s::t a"]))


class Compile(unittest.TestCase):
    """A change that does not compile is a red with the compiler's words in it, and main is asked cheaply."""

    def test_the_verdict_survives_a_list_of_errors(self):
        ps = whole()
        ps[0]["leg"] = {"verdict": "rust_fail", "failing": ["does not compile: error[E0308]: mismatched types"], "errors": ["error[E0308]: mismatched types"]}
        ps[2]["leg"] = {"verdict": "part_unmeasured", "why_unmeasured": "the change's server did not build"}
        v = verdict(ps)
        self.assertEqual((v["verdict"], v["failing"][0]), ("land_fail", "rust: does not compile: error[E0308]: mismatched types"))
        self.assertIn("E0308", v["legs"]["rust"]["detail"])
        json.dumps(v)
        for odd in (None, "", [], {}, "text"):
            light.said_by({"errors": odd or None, "detail": odd if isinstance(odd, str) else None})

    def test_main_is_compiled_for_the_changes_own_targets(self):
        d, ran = tempfile.mkdtemp(), []
        os.makedirs(d + "/crates/s/tests")
        open(d + "/crates/s/tests/old.rs", "w").close()

        class R:
            returncode, stdout, stderr = 0, "", ""
        self.addCleanup(setattr, light, "subprocess", light.subprocess)
        light.subprocess = type("S", (), {"run": staticmethod(lambda cmd, **k: ran.append(cmd) or R)})
        gate = type("G", (), {"SAFE_CARGO": "cargo", "steady_scope": staticmethod(lambda s, t: s), "target_dir": staticmethod(lambda t: "/t"),
                              "build_scope": staticmethod(lambda e, t: e.split()), "compile_errors": staticmethod(lambda t: ["error: x"] if t else [])})
        self.assertEqual(light.main_compiles(gate, "-p s --lib --test old --test added", d), (True, ""))
        self.assertEqual(ran[-1][3:], ["-p", "s", "--lib", "--test", "old"], "a test the change adds is not main's")
        self.assertEqual((light.main_compiles(gate, "-p s --test added", d), len(ran)), ((True, ""), 1), "nothing of main's to compile")
        R.returncode, R.stderr = 101, "boom"
        self.assertEqual(light.main_compiles(gate, "-p s --lib", d), (False, "error: x"))
        R.stderr = ""
        self.assertIsNone(light.main_compiles(gate, "-p s --lib", d)[0])


class Memory(unittest.TestCase):
    def judged(self, kills, said):
        for k, v in {"run_part": lambda n, b, h: {"part": n, "leg": dict(said)}, "killed_for_memory": lambda c=iter(kills): next(c)}.items():
            self.addCleanup(setattr, light, k, getattr(light, k))
            setattr(light, k, v)
        return light.judge("rust.rest", BASE, HEAD)["leg"]

    def test_a_build_the_kernel_killed_is_unmeasured_and_not_the_changes_failure(self):
        leg = self.judged((0, 1), {"verdict": "rust_fail", "failing": ["does not compile: error: signal 9"]})
        self.assertEqual((leg["verdict"], leg["failing"]), ("rust_unmeasured", []))
        self.assertIn("ran out of memory", leg["why_unmeasured"])

    def test_the_same_failure_with_nothing_killed_is_a_failure(self):
        self.assertEqual(self.judged((3, 3), {"verdict": "rust_fail"})["verdict"], "rust_fail")

    def test_a_part_that_raises_is_unmeasured(self):
        self.addCleanup(setattr, light, "run_part", light.run_part)

        def broken(*a):
            raise OSError("disk full")
        light.run_part = broken
        self.assertEqual(light.judge("rust.unit", BASE, HEAD)["leg"]["verdict"], "part_unmeasured")


class MainsServer(unittest.TestCase):
    """What judges a browser failure is main's own server, for these very Rust files, or nothing."""

    def ask(self, kept, now):
        d = tempfile.mkdtemp()
        for k, v in {"MAIN": d, "tree_key": lambda tree: now}.items():
            self.addCleanup(setattr, light, k, getattr(light, k))
            setattr(light, k, v)
        open(os.path.join(d, "amux-server"), "w").close()
        if kept is not None:
            with open(os.path.join(d, "warm.json"), "w") as f:
                json.dump({"key": kept}, f)
        return light.server_of_main("/base")

    def test_the_same_files(self):
        env, how = self.ask("k", "k")
        self.assertEqual((env["AMUX_DASHBOARD_DIR"], how), ("/base/crates/amux-dashboard/static", "prebuilt"))

    def test_anything_else_leaves_the_failure_unjudged(self):
        for kept, now in (("k", "other"), ("", ""), ("k", ""), (None, "k")):
            self.assertRaises(RuntimeError, self.ask, kept, now)


class Trust(unittest.TestCase):
    REPO = "o/r"

    def run_of(self, **kw):
        return dict({"path": ".github/workflows/land-warm.yml", "event": "push", "head_branch": "main", "status": "completed",
                     "conclusion": "success", "head_sha": MAIN, "repository": {"full_name": self.REPO},
                     "head_repository": {"full_name": self.REPO}}, **kw)

    def test_only_land_warms_own_run_on_main_supplies_a_build(self):
        self.assertEqual(light.refuse_warm(self.run_of(), self.REPO), "")
        for bad in ({"path": ".github/workflows/land-hosted.yml"}, {"event": "workflow_dispatch"}, {"head_branch": "land-ci/x"},
                    {"conclusion": "failure"}, {"status": "in_progress"}, {"head_repository": {"full_name": "fork/r"}},
                    {"head_repository": None}, {"head_sha": "main"}, {"path": None}):
            self.assertNotEqual(light.refuse_warm(self.run_of(**bad), self.REPO), "", bad)
        self.assertNotEqual(light.refuse_warm({}, self.REPO), "")

    def test_a_refused_run_is_never_downloaded(self):
        asked = []

        class Said:
            returncode, stderr = 0, ""
            stdout = json.dumps(self.run_of(event="workflow_dispatch", head_branch="land-ci/x"))
        self.addCleanup(setattr, light, "subprocess", light.subprocess)
        light.subprocess = type("S", (), {"run": staticmethod(lambda a, **k: asked.append(a) or Said), "Popen": staticmethod(lambda *a, **k: self.fail("downloaded"))})
        os.environ["GITHUB_REPOSITORY"] = self.REPO
        self.addCleanup(os.environ.pop, "GITHUB_REPOSITORY", None)
        self.assertRaisesRegex(RuntimeError, "land_warm_refused", light.get_warm, "7", "unit")
        self.assertRaises(RuntimeError, light.get_warm, "7; rm", "unit")
        self.assertEqual(len(asked), 1)

    def workflow(self, name):
        with open(os.path.join(ROOT, ".github/workflows", name)) as f:
            t = f.read()
        return t, yaml.safe_load(t)

    def test_a_land_cannot_write_a_build(self):
        t, d = self.workflow("land-hosted.yml")
        self.assertEqual((list(d[True]), d["permissions"]), (["workflow_dispatch"], {"contents": "read", "actions": "read"}))
        self.assertNotIn("permissions", d["jobs"]["part"])
        self.assertNotIn("secrets.", t)
        steps = d["jobs"]["part"]["steps"]
        os.environ.update(GH_TOKEN="t", SOME_SECRET="s")
        self.addCleanup(lambda: (os.environ.pop("GH_TOKEN"), os.environ.pop("SOME_SECRET")))
        for rust in (True, False):
            self.assertFalse({"GH_TOKEN", "SOME_SECRET"} & set(light.part_env(rust)), "no part is given the token")
        for s in steps:
            self.assertNotIn("inputs.", s.get("run", ""))
            self.assertNotIn("cache", s.get("uses", ""))
            self.assertTrue("uses" not in s or len(s["uses"].split("@")[1]) == 40)
        self.assertEqual(d["jobs"]["part"]["runs-on"], "ubuntu-24.04-arm")
        parts = [light.parse_part(p) for m in d["jobs"]["part"]["strategy"]["matrix"]["include"] for p in m["parts"].split()]
        self.assertEqual(sorted({p[0] for p in parts}), sorted(light.NEEDS))
        self.assertEqual(sorted(p for p in parts if p[0] == "e2e"), [("e2e", i, 2) for i in (1, 2)])
        self.assertEqual(len(parts), len(light.NEEDS) + 1, "every other part once")
        self.assertIn("rust.unit", [m["parts"] for m in d["jobs"]["part"]["strategy"]["matrix"]["include"]], "the unit tests compile alone")

    def test_the_build_is_made_on_main_alone(self):
        _, d = self.workflow("land-warm.yml")
        self.assertEqual((list(d[True]), d[True]["push"]["branches"], d["permissions"]), (["push"], ["main"], {}))
        self.assertIn("github.ref == 'refs/heads/main'", d["jobs"]["build"]["if"])
        self.assertIn("vars.LAND_WARM == '1'", d["jobs"]["build"]["if"])
        self.assertEqual(d["jobs"]["build"]["permissions"], {"contents": "read", "actions": "read"})
        self.assertFalse([s for s in d["jobs"]["prune"]["steps"] if "uses" in s], "the job that may delete runs nothing from the tree")


class Overflow(unittest.TestCase):
    """pool_one with a hosted attempt, on a clock that only sleep moves."""

    def setUp(self):
        self.t, self.d, self.started = 0.0, tempfile.mkdtemp(), []
        for k, v in {"LOG": os.path.join(self.d, "log"), "hosted_rust_on": lambda *a: True, "warm_run": lambda *a: "5", "slot_ci_wait": lambda *a: None}.items():
            self.addCleanup(setattr, g, k, getattr(g, k))
            setattr(g, k, v)
        was = os.environ.get("AMUX_LAND_CI_DIR")
        self.addCleanup(lambda: os.environ.pop("AMUX_LAND_CI_DIR") if was is None else os.environ.__setitem__("AMUX_LAND_CI_DIR", was))
        os.environ["AMUX_LAND_CI_DIR"] = self.d

    def line(self):
        d = os.path.join(self.d, "pool", "one")
        return [n for n in os.listdir(d) if not n.startswith(".")]

    def land(self, runner_at, start_at, answer="pool_pass", takes=400):
        """One land: a pool runner is free from `runner_at`, hosted jobs start at `start_at`."""
        attempts = []

        def claim(rid, runners=None):
            if rid not in self.line():
                self.fail("claimed a runner for a land that had left the line")
            return (self.t >= runner_at, 1, "busy")

        def hosted(repo, base, composed, workflow, tag, wait_s, inputs, leave, began, start_s, sleep, clock):
            attempts.append(self.t)
            self.assertEqual((workflow, inputs), ("land-hosted.yml", ("warm=5",)))
            t0 = self.t
            while True:
                if self.t >= start_at:
                    began()
                    self.assertEqual(self.line(), [], "out of the line before a test runs")
                    self.started.append("hosted")
                    self.t += takes
                    return {"verdict": answer, "secs": takes, "why": "lost"}
                if leave():
                    return {"verdict": "pool_fallback", "why": "pool_first"}
                if self.t - t0 >= start_s:
                    return {"verdict": "pool_fallback", "why": "not started"}
                self.t += 5
        for k, v in {"pool_claim": claim, "hosted_check": hosted}.items():
            self.addCleanup(setattr, g, k, getattr(g, k))
            setattr(g, k, v)
        v = g.pool_one(".", BASE, HEAD, sleep=lambda s: setattr(self, "t", self.t + s), clock=lambda: self.t,
                       check=lambda *a: self.started.append("pool") or {"verdict": "pool_pass", "secs": 9})
        self.assertEqual(self.line(), [])
        return v, attempts

    def test_hosted_starts_first(self):
        v, _ = self.land(runner_at=2000, start_at=20)
        self.assertEqual((v["verdict"], self.started, v["queue_s"]), ("pool_pass", ["hosted"], 20))

    def test_it_waits_five_minutes_for_its_machines(self):
        v, attempts = self.land(runner_at=2000, start_at=280)
        self.assertEqual((v["verdict"], self.started, attempts, v["queue_s"]), ("pool_pass", ["hosted"], [0], 280))
        self.started.clear()
        self.land(runner_at=200, start_at=280)
        self.assertEqual(self.started, ["pool"], "a runner that comes free meanwhile is taken")

    def test_a_runner_comes_first(self):
        self.land(runner_at=10, start_at=30)
        self.assertEqual(self.started, ["pool"])
        self.started.clear()
        self.land(runner_at=0, start_at=0)
        self.assertEqual(self.started, ["pool"], "a free runner is taken before anything is asked of GitHub")

    def test_nothing_starts_and_it_asks_again_later(self):
        _, attempts = self.land(runner_at=1000, start_at=5000)
        self.assertEqual(self.started, ["pool"])
        self.assertEqual(attempts, [0, 600])
        self.assertGreaterEqual(attempts[1] - attempts[0], g.HOSTED_RETRY_S)

    def test_a_hosted_run_that_gives_no_answer_goes_back_to_its_place_and_does_not_try_again(self):
        _, attempts = self.land(runner_at=2000, start_at=20, answer="pool_fallback")
        self.assertEqual((self.started, len(attempts)), (["hosted", "pool"], 1))
        with open(g.LOG) as f:
            self.assertIn("verdict=land_hosted_no_start how=lost", f.read())

    def test_a_red_is_the_lands_answer(self):
        v, _ = self.land(runner_at=2000, start_at=20, answer="pool_fail")
        self.assertEqual((v["verdict"], self.started), ("pool_fail", ["hosted"]))

    def test_only_so_many_lands_at_once(self):
        os.makedirs(os.path.join(self.d, "pool"), exist_ok=True)
        held = [g.hosted_slot() for _ in range(g.HOSTED_MAX)]
        self.assertTrue(all(held))
        self.assertIsNone(g.hosted_slot())
        held[0].close()
        self.assertIsNotNone(g.hosted_slot())


class Setting(unittest.TestCase):
    def test_off_by_default_and_never_for_a_change_to_its_own_judge(self):
        rc, files = [0], ["crates/a.rs"]
        for k, v in {"SCOPE_HOME": tempfile.mkdtemp(), "git": lambda *a, **k: "\n".join(files),
                     "sh": lambda *a, **k: type("R", (), {"returncode": rc[0]})()}.items():
            self.addCleanup(setattr, g, k, getattr(g, k))
            setattr(g, k, v)
        self.addCleanup(os.environ.pop, g.HOSTED_KEY, None)
        os.environ.pop(g.HOSTED_KEY, None)
        self.assertFalse(g.hosted_rust_on(".", BASE, HEAD))
        os.environ[g.HOSTED_KEY] = "1"
        self.assertTrue(g.hosted_rust_on(".", BASE, HEAD))
        files.append(".github/workflows/land-hosted.yml")
        self.assertFalse(g.hosted_rust_on(".", BASE, HEAD))
        files.pop()
        rc[0] = 1
        self.assertFalse(g.hosted_rust_on(".", BASE, HEAD))

    def test_the_build_is_an_ancestor_of_the_lands_base(self):
        runs = [{"id": 3, "head_sha": "d" * 40}, {"id": 2, "head_sha": MAIN}, {"id": 1, "head_sha": BASE}]
        for k, v in {"ci_gh": lambda a: (0, json.dumps({"workflow_runs": runs}), ""), "ci_slug": lambda r: "o/r",
                     "is_ancestor": lambda r, a, b: a in (MAIN, BASE)}.items():
            self.addCleanup(setattr, g, k, getattr(g, k))
            setattr(g, k, v)
        self.assertEqual(g.warm_run(".", BASE), "2")
        g.ci_gh = lambda a: (1, "", "down")
        self.assertEqual(g.warm_run(".", BASE), "")


if __name__ == "__main__":
    unittest.main()
