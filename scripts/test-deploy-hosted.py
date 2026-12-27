#!/usr/bin/env python3
"""scripts/deploy_hosted.py: a file GitHub did not attest for this commit is never installed,
and the hosted side never holds the local build back. GitHub and `gh` are stand-ins here; the
race, the unpacking, the refusals and the process stop are the shipped code."""
import importlib.util
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
import unittest.mock
import http.server
import threading
import zipfile
from contextlib import redirect_stdout

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
spec = importlib.util.spec_from_file_location("deploy_hosted", os.path.join(HERE, "deploy_hosted.py"))
H = importlib.util.module_from_spec(spec)
spec.loader.exec_module(H)

SHA, OTHER = "a" * 40, "b" * 40
SERVER = H.MACHO_ARM64 + os.urandom(2 << 20)
CERT = {"sourceRepositoryDigest": SHA, "sourceRepositoryRef": "refs/heads/main",
        "sourceRepositoryURI": "https://github.com/mixpeek/amux", "runnerEnvironment": "github-hosted",
        "buildSignerURI": "https://github.com/mixpeek/amux/.github/workflows/mac-server.yml@refs/heads/main"}


def answer(**over):
    return json.dumps([{"verificationResult": {"signature": {"certificate": {**CERT, **over}}}}])


class FakeGitHub:
    errors = 0

    def __init__(self, files=None, after=0, conclusion="success", down=False, no_run=False):
        self.files, self.at, self.conclusion, self.down, self.no_run = files, time.time() + after, conclusion, down, no_run

    def runs(self):
        if self.down:
            raise H.Unavailable("github_unreachable", "HTTP 401 after 4 tries")
        if self.no_run:
            return []
        done = time.time() >= self.at
        return [{"id": 7, "head_sha": SHA, "head_branch": "main", "event": "push",
                 "created_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                 "status": "completed" if done else "in_progress", "conclusion": self.conclusion if done else None}]

    def artifact(self, run_id, name):
        assert name == "amux-server-mac-" + SHA
        return {"id": 1} if self.files is not None and time.time() >= self.at else None

    def download(self, artifact, dest):
        with zipfile.ZipFile(dest, "w") as z:
            for n, b in self.files.items():
                z.writestr(n, b)


def zst(data):
    return subprocess.run(["zstd", "-qc"], input=data, stdout=subprocess.PIPE, check=True).stdout


class Race(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.d = self.tmp.name
        self.out = os.path.join(self.d, "hosted", "amux-server")
        self.cache = os.path.join(self.d, "cache")
        os.makedirs(os.path.dirname(self.out))
        os.makedirs(self.cache)
        self.bin = os.path.join(self.d, "bin")
        os.makedirs(self.bin)
        self.path = os.environ["PATH"]
        os.environ["PATH"] = self.bin + ":" + self.path
        os.environ["AMUX_DEPLOY_HOSTED_POLL_S"] = "0.2"
        os.environ["AMUX_DEPLOY_HOSTED_START_S"] = "0.5"
        self.good = {H.FILE: zst(SERVER), H.BUNDLE: b"{}", H.FACTS: b'{"build_s": 41}'}
        self.gh_says(0, answer())

    def tearDown(self):
        os.environ["PATH"] = self.path
        self.tmp.cleanup()

    def gh_says(self, rc, text):
        """`gh` as the verifier: also records whether anything was executable when it was asked."""
        with open(os.path.join(self.bin, "answer"), "w") as f:
            f.write(text)
        p = os.path.join(self.bin, "gh")
        with open(p, "w") as f:
            f.write("#!/bin/sh\necho \"$@\" >> '%s/gh.args'\n[ -e '%s' ] && touch '%s/early'\ncat '%s/answer'\nexit %d\n"
                    % (self.d, self.out, self.d, self.bin, rc))
        os.chmod(p, 0o755)

    def race(self, gh, local="sleep 0.1", head_start=0.0):
        h = H.Hosted([SHA], self.out, self.cache, gh)
        buf, t = io.StringIO(), time.time()
        with redirect_stdout(buf):
            rc = H.race(h, ["/bin/sh", "-c", local], head_start, SHA)
        return rc, buf.getvalue(), time.time() - t

    def refused(self, gh, reason):
        """Refused means: compiled here at once in spite of a long head start, nothing left to run."""
        rc, log, took = self.race(gh, "touch '%s/local'" % self.d, head_start=60)
        self.assertEqual(rc, 0, log)
        self.assertTrue(os.path.exists(self.d + "/local"))
        self.assertLess(took, 20, log)
        self.assertIn("source=local", log)
        self.assertIn("verified=no", log)
        self.assertIn("hosted=" + reason, log)
        self.assertFalse(os.path.exists(self.out), "an unverified program was written")
        self.assertEqual(os.listdir(self.cache), [], "the refused download was kept")
        return log

    def test_a_verified_file_wins_and_stops_the_local_build(self):
        pidf = self.d + "/pid"
        rc, log, took = self.race(FakeGitHub(self.good, after=1),
                                  "(sleep 300 & echo $! > '%s'; wait) & wait" % pidf)
        self.assertEqual(rc, 10, log)
        self.assertLess(took, 25)
        self.assertTrue(os.access(self.out, os.X_OK))
        self.assertEqual(open(self.out, "rb").read(), SERVER)
        self.assertFalse(H.alive(int(open(pidf).read())), "the local build's own child is still running")
        self.assertRegex(log, r"source=hosted sha=a{40} hosted_sha=a{40} build_s=41 wait_s=\d+ download_s=\d+ "
                              r"verify_s=\d+ verified=yes .*verdict=deploy_source")
        self.assertFalse(os.path.exists(self.d + "/early"), "the program was unpacked before it was verified")
        args = open(self.d + "/gh.args").read()
        for want in ("--repo mixpeek/amux", "--signer-workflow mixpeek/amux/.github/workflows/mac-server.yml",
                     "--source-ref refs/heads/main", "--source-digest " + SHA, "--signer-digest " + SHA,
                     "--deny-self-hosted-runners"):
            self.assertIn(want, args)

    def test_a_kept_download_is_verified_again(self):
        self.assertEqual(self.race(FakeGitHub(self.good), "sleep 60", 60)[0], 10)
        os.unlink(self.out)
        self.gh_says(1, "")
        rc, log, _ = self.race(FakeGitHub(self.good), "true", 60)
        self.assertEqual(rc, 0)
        self.assertIn("hosted=attestation_refused", log)
        self.assertFalse(os.path.exists(self.out))

    def test_the_local_build_wins_when_it_is_first(self):
        rc, log, took = self.race(FakeGitHub(self.good, after=60), "sleep 0.3")
        self.assertEqual(rc, 0)
        self.assertLess(took, 5)
        self.assertRegex(log, r"source=local .*verified=no .*hosted=still_building")

    def test_refusals(self):
        self.gh_says(1, "")
        log = self.refused(FakeGitHub(self.good), "attestation_refused")
        self.assertIn("verdict=deploy_hosted_refused", log)

    def test_no_attestation(self):
        self.refused(FakeGitHub({H.FILE: self.good[H.FILE]}), "attestation_missing")
        args = self.d + "/gh.args"
        self.assertNotIn("attestation verify", open(args).read() if os.path.exists(args) else "")
        self.refused(FakeGitHub({**self.good, H.BUNDLE: b""}), "attestation_missing")

    def test_gh_passing_the_wrong_thing_is_a_refusal(self):
        for over in ({"sourceRepositoryDigest": OTHER}, {"sourceRepositoryRef": "refs/heads/land-ci/x"},
                     {"runnerEnvironment": "self-hosted"}, {"sourceRepositoryURI": "https://github.com/x/amux"},
                     {"buildSignerURI": CERT["buildSignerURI"].replace("mac-server", "rust")}):
            self.gh_says(0, answer(**over))
            self.refused(FakeGitHub(self.good), "attestation_unread")
        for text in ("[]", "", "ok"):
            self.gh_says(0, text)
            self.refused(FakeGitHub(self.good), "attestation_unread")

    def test_an_attested_file_that_is_no_mac_server(self):
        self.refused(FakeGitHub({**self.good, H.FILE: zst(b"\x7fELF" + os.urandom(2 << 20))}), "not_a_mac_server")
        self.refused(FakeGitHub({**self.good, H.FILE: b"not zstd"}), "binary_corrupt")

    def test_nothing_hosted_means_the_local_build_starts_at_once(self):
        self.refused(FakeGitHub(down=True), "github_unreachable")
        self.refused(FakeGitHub(no_run=True), "no_hosted_build")
        self.refused(FakeGitHub(conclusion="cancelled"), "hosted_build_cancelled")

    def test_the_head_start_holds_the_local_build(self):
        rc, log, took = self.race(FakeGitHub(self.good, after=1), "touch '%s/local'" % self.d, head_start=30)
        self.assertEqual(rc, 10, log)
        self.assertFalse(os.path.exists(self.d + "/local"))

    def test_a_failed_local_build_waits_for_the_hosted_one(self):
        self.assertEqual(self.race(FakeGitHub(self.good, after=2), "exit 101")[0], 10)
        shutil.rmtree(self.cache)
        os.makedirs(self.cache)
        rc, log, _ = self.race(FakeGitHub(conclusion="failure"), "exit 101")
        self.assertEqual(rc, 101)
        self.assertIn("source=none", log)
        # 10 means "hosted" to the caller, so a local build that exits 10 cannot say it.
        self.assertEqual(self.race(FakeGitHub(conclusion="failure"), "exit 10")[0], 1)

    def test_github_reads_are_bounded(self):
        gh = H.GitHub(threading.Event())
        gh.pause, gh.token = 0.01, lambda fresh=False: None
        real, H.API = H.API, "http://127.0.0.1:9"
        try:
            with self.assertRaises(H.Unavailable) as e:
                gh.runs()
        finally:
            H.API = real
        self.assertEqual((e.exception.reason, gh.errors), ("github_unreachable", 4))


    def test_roots_that_do_not_pass_decide_nothing(self):
        """Only the plain question can refuse, and only a real pass passes."""
        with open(os.path.join(self.bin, "gh"), "w") as f:
            f.write("#!/bin/sh\necho \"$@\" >> '%s/gh.args'\ncase \"$*\" in *custom-trusted-root*) exit 1;; esac\ncat '%s/answer'\n"
                    % (self.d, self.bin))
        rc, log, _ = self.race(FakeGitHub(self.good), "sleep 60", head_start=60)
        self.assertEqual(rc, 10, log)
        asked = [l for l in open(self.d + "/gh.args") if "attestation verify" in l]
        self.assertEqual(["custom-trusted-root" in l for l in asked], [True, False])
        self.assertTrue(all("--deny-self-hosted-runners" in l and SHA in l for l in asked))


class Download(unittest.TestCase):
    """Several connections give the same bytes, the storage never sees the token, and a storage
    that will not serve parts is read the plain way."""

    def fetch(self, ranges, lie=0):
        data, seen = os.urandom(300000), []

        class Server(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_GET(self):
                if self.path.startswith("/repos/"):
                    self.send_response(302)
                    self.send_header("Location", "http://127.0.0.1:%d/blob" % self.server.server_port)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                r = self.headers.get("Range")
                seen.append((r, self.headers.get("Authorization")))
                body = data
                if r and ranges:
                    a, b = map(int, r[6:].split("-"))
                    body = data[a:b + 1]
                    self.send_response(206)
                    self.send_header("Content-Range", "bytes %d-%d/%d" % (a, b, len(data) + lie))
                else:
                    self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                try:
                    self.wfile.write(body)
                except OSError:
                    pass
        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Server)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        gh = H.GitHub(threading.Event())
        gh.token, gh.split_above, gh.pause = (lambda fresh=False: "secret"), 1000, 0.01
        real, H.API = H.API, "http://127.0.0.1:%d" % srv.server_port
        try:
            with tempfile.TemporaryDirectory() as d:
                gh.download({"id": 1, "size_in_bytes": len(data)}, d + "/z")
                self.assertEqual(open(d + "/z", "rb").read(), data)
        finally:
            H.API = real
            srv.shutdown()
            srv.server_close()
        self.assertEqual({a for _, a in seen}, {None}, "the storage was sent the token")
        return gh.parts, [r for r, _ in seen]

    def test_parts(self):
        parts, asked = self.fetch(ranges=True)
        self.assertEqual((parts, len(asked), None in asked), (8, 8, False))

    def test_a_storage_without_parts(self):
        parts, asked = self.fetch(ranges=False)
        self.assertEqual((parts, asked[-1]), (1, None))

    def test_a_size_that_does_not_match_is_not_put_together(self):
        self.assertEqual(self.fetch(ranges=True, lie=5)[0], 1)


class ManyGitHub(FakeGitHub):
    """Several commits' runs: {sha: (conclusion, or None while it builds)}."""

    def __init__(self, runs, files=None):
        super().__init__(files)
        self.by = runs

    def runs(self):
        return [{"id": n, "head_sha": s, "head_branch": "main", "event": "push",
                 "created_at": "2026-12-26T23:%02d:00Z" % n, "status": "completed" if c else "queued", "conclusion": c}
                for n, (s, c) in enumerate(self.by.items(), 1)]

    def artifact(self, run_id, name):
        s = name[len("amux-server-mac-"):]
        return {"id": 1} if self.by.get(s) == "success" else None


class GivesWay(unittest.TestCase):
    """A compile here ends for a newer commit only when that one is the gate's green target and
    its file is already downloaded and verified."""
    gh_says, tearDown = Race.gh_says, Race.tearDown     # its stand-ins, not its tests again

    def setUp(self):
        Race.setUp(self)
        self.repo, env = self.d + "/repo", {**os.environ, "GIT_CONFIG_GLOBAL": "/dev/null"}
        def git(*a):
            return subprocess.run(["git", "-C", self.repo, "-c", "user.name=t", "-c", "user.email=t@t", *a],
                                  check=True, capture_output=True, text=True, env=env).stdout.strip()
        os.makedirs(self.repo)
        git("init", "-q", "-b", "main")
        def commit(m):
            git("commit", "-q", "--allow-empty", "-m", m)
            return git("rev-parse", "HEAD")
        self.old, self.new = commit("one"), commit("two")
        git("checkout", "-q", "--detach", self.old)
        self.side = commit("not after two")
        self.gate(self.new)

    def gate(self, target, verdict="ci_gate_clear"):
        with open(self.d + "/gate", "w") as f:
            json.dump({"verdict": verdict, "target": target}, f)

    def go(self, runs, local, head_start=0.0, says=None, sha=None):
        sha = sha or self.old
        self.gh_says(0, answer(sourceRepositoryDigest=self.new) if says is None else says)
        gh = ManyGitHub(runs, self.good)
        h, n = H.Hosted([sha], self.out, self.cache, gh), H.Newer(self.repo, sha, [], self.cache, gh, self.d + "/gate", 0.3)
        buf, t = io.StringIO(), time.time()
        with redirect_stdout(buf):
            rc = H.race(h, ["/bin/sh", "-c", local], head_start, sha, n, self.d + "/done")
        return rc, buf.getvalue(), time.time() - t

    def test_a_newer_verified_build_ends_this_compile(self):
        pidf = self.d + "/pid"
        rc, log, took = self.go({self.old: "failure", self.new: "success"}, "echo $$ > '%s'; sleep 300 & wait" % pidf)
        self.assertEqual(rc, 11, log)
        self.assertLess(took, 60)
        self.assertRegex(log, "verdict=deploy_superseded to=%s file=%s\n" % (self.new, self.new))
        self.assertIn("source=superseded", log)
        self.assertEqual(open(self.d + "/done").read(), self.new + "\n", "the finished build that waits now")
        self.assertEqual(open(self.d + "/done.hosted").read(), "%s %s\n" % (self.new, self.new))
        self.assertFalse(os.path.exists(self.out), "something was put in place")
        self.assertEqual(os.listdir(self.cache), [self.new], "the newer file is not there for the next pass")
        if os.path.exists(pidf):
            self.assertFalse(H.alive(int(open(pidf).read())))

    def stays(self, runs, **k):
        rc, log, _ = self.go(runs, "sleep 4", **k)
        self.assertEqual(rc, 0, log)
        self.assertNotIn("deploy_superseded", log)
        self.assertFalse(os.path.exists(self.d + "/done"))

    def test_what_does_not_end_it(self):
        ready = {self.old: "failure", self.new: "success"}
        self.stays(ready, says="[]")                        # its attestation is not good
        self.stays({self.old: "failure", self.new: "failure"})
        for target, verdict in ((self.side, "ci_gate_clear"), (self.old, "ci_gate_clear"), (self.new, "ci_gate_no_green"), ("", "ci_gate_clear")):
            self.gate(target, verdict)
            self.stays(ready)
        os.unlink(self.d + "/gate")
        self.stays(ready)

    def test_the_file_is_verified_and_the_gate_asked_again_before_the_compile_is_touched(self):
        gate, seen = self.d + "/gate", []
        real = H.verify
        def verify(*a, **k):
            seen.append("verified")
            real(*a, **k)
            self.gate(self.new, "ci_gate_no_green")     # the gate turns while the file is checked
        with unittest.mock.patch.object(H, "verify", verify):
            self.stays({self.old: "failure", self.new: "success"})
        self.assertIn("verified", seen)
        self.gate(self.new)
        order = []
        stop = H.stop_tree
        def verified(*a, **k):
            real(*a, **k)
            order.append("verified")
        with unittest.mock.patch.object(H, "verify", verified), \
                unittest.mock.patch.object(H, "stop_tree", lambda p, **k: (order.append("stopped"), stop(p, **k))):
            rc, log, _ = self.go({self.old: "failure", self.new: "success"}, "sleep 300", head_start=0)
        self.assertEqual(rc, 11, log)
        self.assertEqual(order[0], "verified")
        self.assertNotIn("verified", order[1:])

    def test_the_pass_after_it_installs_that_file_or_compiles(self):
        """Never neither: the next pass has the file, and when it is no good, a compile."""
        ready = {self.old: "failure", self.new: "success"}
        self.assertEqual(self.go(ready, "sleep 300")[0], 11)
        rc, log, _ = self.go(ready, "sleep 300", head_start=60, sha=self.new)
        self.assertEqual(rc, 10, log)
        self.assertTrue(os.access(self.out, os.X_OK))
        os.unlink(self.out)
        rc, log, _ = self.go(ready, "true", head_start=60, sha=self.new, says="[]")
        self.assertEqual(rc, 0, log)
        self.assertIn("source=local", log)
        self.assertFalse(os.path.exists(self.out))

    def test_after_a_failed_hosted_build_a_newer_one_on_its_way_keeps_the_head_start(self):
        rc, log, took = self.go({self.old: "cancelled", self.new: None}, "true", head_start=0)
        self.assertEqual(rc, 0, log)
        n = H.Newer(self.repo, self.old, [], self.cache, ManyGitHub({self.old: "cancelled", self.new: None}), self.d + "/gate", 0.3)
        n.look()
        self.assertTrue(n.coming)
        n = H.Newer(self.repo, self.new, [], self.cache, ManyGitHub({self.old: None, self.new: "failure"}), self.d + "/gate", 0.3)
        n.look()
        self.assertFalse(n.coming, "an older build still running is no reason to wait")
        t = time.time()
        rc, log, took = self.go({self.old: "failure"}, "true", head_start=600)
        self.assertEqual(rc, 0, log)
        self.assertLess(took, 30, "nothing is coming, so the compile starts at once")

    def test_a_newer_file_for_a_build_that_waits(self):
        self.gh_says(0, answer(sourceRepositoryDigest=self.new))
        ask = lambda runs, sha=None, target=None: H.newest(self.repo, sha or self.old, target or self.new, [], self.cache, ManyGitHub(runs, self.good))
        ready = {self.old: "success", self.new: "success"}
        self.assertEqual(ask(ready), "%s %s" % (self.new, self.new))
        self.assertEqual(os.listdir(self.cache), [self.new])
        self.assertEqual(ask({self.new: None}), "", "still building")
        self.assertEqual(ask(ready, target=self.side), "", "not built")
        self.assertEqual(ask({self.old: "success", self.side: "success"}, sha=self.new, target=self.side), "", "it does not contain the one that waits")
        self.gh_says(0, "[]")
        self.assertEqual(ask(ready), "", "not verified")

    def test_the_builders_take_11_as_no_failure(self):
        for f, word in (("rust-prebuild.sh", "prebuild_superseded"), ("rust-auto-build.sh", "deploy_build_superseded")):
            s = open(os.path.join(HERE, f)).read()
            i = s.index(word)
            self.assertIn('rc" = 11', s[max(0, i - 1200):i])
            self.assertRegex(s, 'deploy_hosted.py" race (.|\n)*?--done ', "nobody records the build that took over")


class WhichCommit(unittest.TestCase):
    def test_only_commits_with_the_same_compile_inputs(self):
        with tempfile.TemporaryDirectory() as d:
            def g(*a):
                return subprocess.run(["git", "-C", d, "-c", "user.name=t", "-c", "user.email=t@t", *a],
                                      check=True, capture_output=True, text=True).stdout.strip()
            def commit(path, text):
                os.makedirs(os.path.dirname(os.path.join(d, path)) or d, exist_ok=True)
                open(os.path.join(d, path), "w").write(text)
                g("add", "-A")
                g("commit", "-qm", path)
                return g("rev-parse", "HEAD")
            g("init", "-q")
            commit("crates/a.rs", "1")
            server = commit("crates/a.rs", "2")
            docs = commit("docs/x.md", "1")
            tip = commit("docs/x.md", "2")
            self.assertEqual(H.candidates(d, tip, ["skills/a.md"]), [tip, docs, server])
            skill = commit("skills/a.md", "1")
            self.assertEqual(H.candidates(d, skill, ["skills/a.md"]), [skill])


class Wiring(unittest.TestCase):
    def test_off_by_default_and_a_head_start_only_when_strained(self):
        b = ". '%s/deploy-hosted-setting.sh'" % HERE
        for name in ("rust-auto-build.sh", "rust-prebuild.sh"):     # one place for it (A10)
            with open(os.path.join(HERE, name)) as f:
                self.assertNotRegex(f.read(), "AMUX_DEPLOY_HOSTED(_HEADSTART_S)?[:=}]", name)
        with tempfile.TemporaryDirectory() as d:
            env = os.path.join(d, "server.env")

            def ask(strained, text="", **e):
                open(env, "w").write(text)
                r = subprocess.run(["bash", "-c", "set -euo pipefail\n%s\nif x=$(deploy_hosted_head_start %s); then echo on $x; "
                                    "else echo off; fi" % (b, strained)], capture_output=True, text=True,
                                   env={"PATH": os.environ["PATH"], "HOME": d, "AMUX_SERVER_ENV": env,
                                        "AMUX_TEST_HOSTED_MAC": "1", **e})
                return r.stdout.strip() + r.stderr
            self.assertEqual(ask(1), "off")
            self.assertEqual(ask(1, "AMUX_DEPLOY_HOSTED=0\n"), "off")
            self.assertEqual(ask(0, "AMUX_DEPLOY_HOSTED=1\n"), "on 0")
            self.assertEqual(ask(1, 'AMUX_DEPLOY_HOSTED="1"\n'), "on 420")
            self.assertEqual(ask(1, "AMUX_DEPLOY_HOSTED=1\nAMUX_DEPLOY_HOSTED_HEADSTART_S=60\n"), "on 60")
            self.assertEqual(ask(1, "AMUX_DEPLOY_HOSTED=1\n", AMUX_TEST_HOSTED_MAC="0"), "off")

    def test_the_workflow_keeps_its_promises(self):
        y = open(os.path.join(ROOT, ".github/workflows/mac-server.yml")).read()
        on = y[y.index("\non:"):y.index("\npermissions:")]
        self.assertEqual(re.findall(r"^  (\w+):", on, re.M), ["push"])
        self.assertIn("branches: [main]", on)
        self.assertEqual(set(re.findall(r"runs-on: (.*)", y)), {"ubuntu-24.04-arm"})
        self.assertIn("cancel-in-progress: false", y, "a busy main would stop every cold build")
        for use in re.findall(r"uses: (\S+)", y):
            self.assertRegex(use, r"@[0-9a-f]{40}$")
        self.assertNotIn("paths:", on, "a list kept here goes wrong with the next include; `needed` asks the compile")
        self.assertRegex(y, r"(?s)\n  build:\n    needs: decide\n    if: needs.decide.outputs.build == 'yes' &&")

    def test_the_saved_build_takes_no_cache_and_carries_one_generation(self):
        with open(os.path.join(ROOT, ".github/workflows/mac-server.yml")) as f:
            self.assertNotIn("actions/cache", f.read(), "it filled the repository's caches and evicted everyone's")
        with open(os.path.join(HERE, "mac-server-build.sh")) as f:
            fn = re.search(r"(?ms)^superseded_generations\(\) \{.*?^\}", f.read()).group(0)
        with tempfile.TemporaryDirectory() as d:
            def put(path, age):
                p = os.path.join(d, path)
                os.makedirs(os.path.dirname(p), exist_ok=True)
                with open(p, "w") as f:
                    f.write("x")
                for q in (p, os.path.dirname(p), os.path.dirname(os.path.dirname(p))):
                    os.utime(q, (1e9 - age, 1e9 - age))
            for c in ("amux-server", "amux-core"):
                put("crates/%s/Cargo.toml" % c, 0)
                with open(os.path.join(d, "crates/%s/Cargo.toml" % c), "w") as f:
                    f.write('[package]\nname = "%s"\n' % c)
            deps, inc = "target/mac/deploy/deps/", "target/mac/deploy/incremental/"
            new, old = "a" * 16, "b" * 16
            keep = [deps + "libamux_server-%s.rlib" % new, deps + "amux_server-%s.d" % new, deps + "amux_server-%s" % ("c" * 16),
                    deps + "libamux_core-%s.rlib" % old, deps + "libserde-%s.rlib" % old, deps + "libserde-%s.rlib" % new,
                    inc + "amux_server-1/s-x/f", inc + "amux_server-2/s-x/f", inc + "amux_core-9/s-x/f"]
            drop = [deps + "libamux_server-%s.rlib" % old, deps + "libamux_server-%s.rmeta" % old, deps + "amux_server-%s" % ("d" * 16),
                    inc + "amux_server-3/s-x/f", inc + "amux_server-4/s-x/f"]
            for p in keep:
                put(p, 10)
            for p in drop:
                put(p, 900)
            r = subprocess.run(["bash", "-c", "set -e; %s\nsuperseded_generations" % fn], cwd=d, capture_output=True, text=True)
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertIn("verdict=mac_server_generations_dropped", r.stdout)
            self.assertEqual([p for p in keep if not os.path.exists(os.path.join(d, p))], [])
            self.assertEqual([p for p in drop if os.path.exists(os.path.join(d, p))], [])

    def test_a_push_builds_exactly_when_the_compile_reads_what_it_changed(self):
        env = {k: v for k, v in os.environ.items() if not k.startswith(("GIT_", "GITHUB_"))}
        env.update(GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t")
        with tempfile.TemporaryDirectory() as d:
            def git(*a):
                return subprocess.run(["git", "-C", d, *a], env=env, check=True, capture_output=True, text=True).stdout.strip()

            def put(path, text):
                p = os.path.join(d, path)
                os.makedirs(os.path.dirname(p), exist_ok=True)
                with open(p, "w") as f:
                    f.write(text)

            def push(path, text):
                before = git("rev-parse", "HEAD")
                put(path, text)
                git("add", "-A")
                git("commit", "-qm", path)
                return needed(before)

            def needed(before):
                r = subprocess.run(["bash", "scripts/mac-server-build.sh", "needed", before], cwd=d, env=env, capture_output=True, text=True)
                self.assertEqual(r.returncode, 0, r.stderr)
                return re.search(r"^build=(\w+)$", r.stdout, re.M).group(1)
            for f in ("mac-server-build.sh", "ci-rust-key.mjs"):
                put("scripts/" + f, open(os.path.join(HERE, f)).read())
            put("Cargo.toml", "[workspace]\n")
            put("crates/s/Cargo.toml", "[package]\n")
            put("crates/s/src/lib.rs", 'const A: &str = include_str!("../../../skills/a.md");\n')
            put("skills/a.md", "a\n")
            put("skills/b.md", "b\n")
            git("init", "-q")
            git("add", "-A")
            git("commit", "-qm", "base")
            self.assertEqual(push("docs/x.md", "x\n"), "no")
            self.assertEqual(push("skills/b.md", "2\n"), "no")
            self.assertEqual(push("skills/a.md", "2\n"), "yes")
            self.assertEqual(push("crates/s/src/lib.rs", 'const A: &str = include_str!("../../../skills/b.md");\n'), "yes")
            self.assertEqual(push("skills/b.md", "3\n"), "yes", "a new include is known at once, with no list to edit")
            self.assertEqual(push("skills/a.md", "3\n"), "no")
            self.assertEqual(needed("0" * 40), "yes", "a push whose start is unknown is built")
            self.assertEqual(needed(""), "yes", "nor is one that names none left out")
            self.assertEqual(push("crates/s/src/m.rs", "const B: &str = include_str!(NAME);\n"), "yes")
            self.assertEqual(push("docs/x.md", "y\n"), "yes", "a list that cannot be read is built")


if __name__ == "__main__":
    unittest.main(warnings="ignore")
