#!/usr/bin/env python3
"""A change's priority orders the runner line, live, and nothing else (scripts/release_priority.py)."""
import http.server, importlib.util, json, os, subprocess, sys, tempfile, threading, time, unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import release_priority as rp  # noqa: E402

CASES = json.load(open(os.path.join(HERE, "release-priority-cases.json")))


def land_gate():
    spec = importlib.util.spec_from_file_location("land_gate", os.path.join(HERE, "land_gate.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    # The server's word: what `server` holds, or no answer when it is None.
    m.server = {}
    m.api = lambda method, path, body=None: (0, {}) if m.server is None else (200, {"set": m.server})
    return m


class Priority(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.home = self.tmp.name
        self.addCleanup(self.tmp.cleanup)
        old = os.environ.get("AMUX_HOME")
        os.environ["AMUX_HOME"] = self.home
        self.addCleanup(lambda: os.environ.pop("AMUX_HOME") if old is None else os.environ.__setitem__("AMUX_HOME", old))

    def put(self, settings):
        os.makedirs(os.path.join(self.home, "pipelines"), exist_ok=True)
        with open(os.path.join(self.home, "pipelines", "priority.json"), "w") as f:
            json.dump({"set": settings}, f)

    def test_the_cases_the_server_answers_too(self):
        self.put(CASES["settings"])
        every = rp.read()
        for c in CASES["cases"]:
            state, _ = rp.of(every, c["keys"])
            self.assertEqual(state, c["state"], c)
            if state:
                self.assertEqual(rp.head_start(every, c["keys"])[1], c["head_start"], c)

    def test_the_numbers_the_server_uses_too(self):
        self.assertEqual(rp.worker_priority.HEAD_START_S, CASES["workers"])
        self.assertEqual(rp.STATES["low"], -CASES["low_yields_s"])

    def test_mixed_priorities_and_low_does_not_starve(self):
        g = land_gate()
        self.put(CASES["settings"])
        o = CASES["order"]
        g.server = CASES["settings"]
        self.assertEqual(g.pool_order({n: {"at": at, "requests": keys} for n, at, keys in o["waiting"]}), o["served"])

    def test_off_is_the_order_of_arrival(self):
        g = land_gate()
        self.put(CASES["settings"])
        g.server = CASES["settings"]
        waiting = {n: {"at": at, "requests": keys, "lane": "w" if n == "late" else ""} for n, at, keys in CASES["order"]["waiting"]}
        os.makedirs(os.path.join(self.home, "sessions"))
        with open(os.path.join(self.home, "sessions", "w.env"), "w") as f:
            f.write("AMUX_WORKER_PRIORITY=high\n")
        on = g.pool_order(waiting)
        self.assertLess(on.index("late"), on.index("old"), "a high worker's check goes ahead with nothing set on it")
        arrival = [n for n, _, _ in sorted(CASES["order"]["waiting"], key=lambda x: x[1])]
        self.assertNotEqual(arrival, on)
        for value, want in (("0", arrival), ("off", arrival), ("1", on)):
            with open(os.path.join(self.home, "server.env"), "w") as f:
                f.write("OTHER=x\nAMUX_RELEASE_PRIORITY=%s\n" % value)
            self.assertEqual(g.pool_order(waiting), want, value + ", read again with no restart")
        with open(os.path.join(self.home, "server.env"), "w") as f:
            f.write("AMUX_RELEASE_PRIORITY=0\n")
        os.environ["AMUX_RELEASE_PRIORITY"] = "1"
        self.addCleanup(os.environ.pop, "AMUX_RELEASE_PRIORITY")
        self.assertEqual(g.pool_order(waiting), arrival, "a worker's own shell does not turn it on for itself")
        self.assertEqual(rp.read(), {})

    def test_a_check_already_waiting_moves_when_the_setting_does(self):
        g = land_gate()
        d = os.path.join(self.home, "pool")
        g.pool_queue_dir = lambda: d
        os.makedirs(os.path.join(d, "one"))
        now = time.time()
        for n, at, req in [("1-a", now - 300, []), ("2-b", now - 200, ["MSG-7"]), ("3-c", now - 100, [])]:
            with open(os.path.join(d, "one", n), "w") as f:
                json.dump({"pid": os.getpid(), "lane": "", "at": at, "requests": req, "head": n}, f)
        busy = os.path.join(d, "one", "0-busy")
        with open(busy, "w") as f:
            json.dump({"pid": os.getpid(), "at": now, "claimed": now}, f)
        self.assertEqual(g.pool_claim("2-b", 1)[1], 2, "arrival order with nothing set")
        self.put({"MSG-7": {"state": "low", "at": now}})
        self.assertEqual(g.pool_claim("2-b", 1)[1], 3)
        self.put({"MSG-7": {"state": "first", "at": now}})
        g.server = {"MSG-7": {"state": "first", "at": now}}
        self.assertEqual([g.pool_claim(n, 1)[1] for n in ("1-a", "2-b", "3-c")], [2, 1, 3])
        os.remove(busy)
        self.assertFalse(g.pool_claim("1-a", 1)[0], "one runner, and it is not this one's turn")
        self.assertTrue(g.pool_claim("2-b", 1)[0])

    def test_two_ages_of_gate_never_leave_a_runner_idle(self):
        new, old = land_gate(), land_gate()
        old.release_priority = lambda: None   # arrival order only, as before priorities
        d = os.path.join(self.home, "pool")
        now = time.time()
        os.makedirs(os.path.join(d, "one"))
        self.put({"MSG-7": {"state": "low", "at": now}})
        for n, at, req in [("1-low", now - 300, ["MSG-7"]), ("2-old", now - 200, [])]:
            with open(os.path.join(d, "one", n), "w") as f:
                json.dump({"pid": os.getpid(), "lane": "", "at": at, "requests": req}, f)
        said = []
        for g in (new, old):
            g.pool_queue_dir = lambda: d
            g.log = said.append
        self.assertEqual(new.pool_claim("1-low", 1)[:2], (False, 2), "the new gate puts the other first")
        self.assertEqual(old.pool_claim("2-old", 1)[:2], (False, 2), "and the older gate puts this one first")
        idle = os.path.join(d, "one", ".idle")
        with open(idle) as f:
            seen = json.load(f)
        with open(idle, "w") as f:
            json.dump(dict(seen, at=now - new.POOL_IDLE_S - 1), f)
        self.assertTrue(new.pool_claim("1-low", 1)[0], "a runner free that long is taken")
        self.assertTrue(any("land_pool_order_disagreed id=1-low" in l for l in said))
        self.assertEqual(old.pool_claim("2-old", 1)[:2], (False, 1), "one runner, one check")
        # The next free runner starts its own count.
        os.remove(os.path.join(d, "one", "1-low"))
        for n, at, req in [("0-low", now - 400, ["MSG-7"])]:
            with open(os.path.join(d, "one", n), "w") as f:
                json.dump({"pid": os.getpid(), "lane": "", "at": at, "requests": req, "claimed": now}, f)
        self.assertFalse(new.pool_claim("2-old", 1)[0], "every runner is busy, however long it was free before")

    def test_a_raise_written_by_hand_is_not_a_raise(self):
        g = land_gate()
        said = []
        g.log = said.append
        w = {"old": {"at": 10}, "mine": {"at": 20, "requests": ["MSG-7"]}}
        rp._ASKED.clear()
        self.put({"MSG-7": {"state": "first", "at": 5}})
        for server, why in [({}, "nothing set there"), ({"MSG-7": {"state": "low", "at": 5}}, "another setting"), ({"MSG-7": {"state": "first", "at": 4}}, "an old one"), (None, "no answer")]:
            g.server = server
            g._PRIORITY_SAID.clear()
            self.assertEqual(g.pool_order(w), ["old", "mine"], why)
            self.assertEqual(g.pool_order(w), ["old", "mine"], why + ", again")
        self.assertEqual(len([l for l in said if "land_pool_priority_mismatch key=MSG-7" in l]), 4)
        g.server = {"MSG-7": {"state": "first", "at": 5}}
        self.assertEqual(g.pool_order(w), ["mine", "old"])
        g.server = None
        self.assertEqual(g.pool_order(w), ["mine", "old"], "asked once: that setting never changes")
        self.put({"MSG-7": {"state": "low", "at": 6}})
        self.assertEqual(g.pool_order({"mine": {"at": 10, "requests": ["MSG-7"]}, "old": {"at": 20}}), ["old", "mine"], "going back needs no word")

    def test_a_priority_on_the_message_survives_a_rebase(self):
        r = os.path.join(self.home, "r")
        def git(*a):
            return subprocess.run(["git", "-C", r, "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"] + list(a),
                                  check=True, capture_output=True, text=True).stdout.strip()
        os.makedirs(r)
        git("init", "-q", "-b", "main")
        def commit(name, msg):
            with open(os.path.join(r, name), "w") as f:
                f.write(name)
            git("add", name)
            git("commit", "-qm", msg)
            return git("rev-parse", "HEAD")
        base = commit("a", "base")
        git("checkout", "-qb", "work")
        old = commit("b", "feat: b\n\nAmux-Request: MSG-7, MSG-8")
        git("checkout", "-q", "main")
        moved = commit("c", "other")
        git("checkout", "-q", "work")
        before = rp.keys_of(r, base + "..work")
        git("rebase", "-q", "main")
        self.assertNotEqual(git("rev-parse", "HEAD"), old)
        after = rp.keys_of(r, moved + "..work")
        self.assertEqual(before, after)
        self.assertEqual(after[:2], ["MSG-7", "MSG-8"])
        self.assertEqual(len(after), 3, "and its patch-id, for a change that cites nothing")
        self.put({"MSG-8": {"state": "high", "at": 1}})
        class Server(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b'{"set":{"MSG-8":{"at":1,"state":"high"}}}' if "MSG-8" in self.path else b'{"set":{}}')
            def log_message(self, *a):
                pass
        web = http.server.HTTPServer(("127.0.0.1", 0), Server)
        threading.Thread(target=web.serve_forever, daemon=True).start()
        self.addCleanup(web.server_close)
        self.addCleanup(web.shutdown)
        out = subprocess.run([sys.executable, os.path.join(HERE, "release_priority.py"), moved + "..work"], cwd=r, capture_output=True, text=True,
                             env=dict(os.environ, AMUX_HOME=self.home, AMUX_URL="http://127.0.0.1:%d" % web.server_port)).stdout
        self.assertEqual(out.strip(), "high 21600 MSG-8")

    def test_an_unreadable_record_holds_nobody_up(self):
        os.makedirs(os.path.join(self.home, "pipelines"))
        with open(os.path.join(self.home, "pipelines", "priority.json"), "w") as f:
            f.write("{half")
        self.assertEqual(rp.read(), {})


if __name__ == "__main__":
    unittest.main()
