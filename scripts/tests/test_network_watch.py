"""Tests for scripts/network_watch.py's request-log reader. Run: python3 scripts/tests/test_network_watch.py

On 2026-12-25 the append-only tables, _amux_request_log among them, moved out of amux.db into
amux-history.db (scripts/split-history-db.py). The watch read only amux.db, so every run exited 2
with "no such table: _amux_request_log" and the 10-minute network watch went dark.
"""
import importlib.util, os, sqlite3, sys, tempfile, time, unittest
from pathlib import Path

TMP = Path(tempfile.mkdtemp())
os.environ["NETWORK_WATCH_DB"] = str(TMP / "amux.db")
os.environ["NETWORK_WATCH_STATE"] = str(TMP / "state")
os.environ.pop("NETWORK_WATCH_HISTORY_DB", None)
SCRIPT = Path(os.environ.get("NETWORK_WATCH_SCRIPT", Path(__file__).resolve().parent.parent / "network_watch.py"))
spec = importlib.util.spec_from_file_location("network_watch", SCRIPT)
nw = importlib.util.module_from_spec(spec)
spec.loader.exec_module(nw)


def make_db(path: Path, with_log: bool, rows=()):
    if path.exists():
        path.unlink()
    con = sqlite3.connect(path)
    con.execute("create table sessions (name text)")
    if with_log:
        con.execute("create table _amux_request_log (ts real, client_ip text, status integer)")
        con.executemany("insert into _amux_request_log values (?,?,?)", rows)
    con.commit()
    con.close()


class RequestLogLocation(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp(dir=TMP))
        self.live, self.hist = self.dir / "amux.db", self.dir / "amux-history.db"
        nw.DB, nw.HISTORY_DB = self.live, self.hist

    def test_history_sibling_is_the_default(self):
        # The schedule sets no history path, so the default must sit next to the live database.
        fresh = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(fresh)
        self.assertEqual(fresh.HISTORY_DB, TMP / "amux-history.db")

    def test_after_the_split_reads_the_history_database(self):
        make_db(self.live, with_log=False)
        make_db(self.hist, with_log=True, rows=[(100.0, "100.64.0.9", 401), (101.0, "100.64.0.9", 200),
                                                 (102.0, "127.0.0.1", 200)])
        reqs = nw.requests_since(50.0, set())
        self.assertEqual(reqs["db"], "amux-history.db")
        clients = {ip: (n, fails) for ip, n, fails, _ in reqs["clients"]}
        self.assertEqual(clients["100.64.0.9"], (2, 1))
        self.assertEqual(reqs["newest"], 102.0)

    def test_before_the_split_reads_the_live_database(self):
        make_db(self.live, with_log=True, rows=[(10.0, "127.0.0.1", 200)])
        reqs = nw.requests_since(0.0, set())
        self.assertEqual(reqs["db"], "amux.db")
        self.assertEqual(len(reqs["clients"]), 1)

    def test_history_wins_when_both_hold_the_table(self):
        # The split leaves an empty shell behind for a moment; the history copy is the live log.
        make_db(self.live, with_log=True)
        make_db(self.hist, with_log=True, rows=[(5.0, "127.0.0.1", 200)])
        self.assertEqual(nw.request_log_db(), self.hist)

    def test_neither_holds_it_names_every_file_read(self):
        make_db(self.live, with_log=False)
        with self.assertRaises(nw.CouldNotRun) as cm:
            nw.requests_since(0.0, set())
        msg = str(cm.exception)
        self.assertIn(str(self.hist), msg)
        self.assertIn("missing", msg)
        self.assertIn(str(self.live), msg)
        self.assertIn("no table", msg)


class LsofBudget(unittest.TestCase):
    """On 2026-12-25 one socket listing took 18 to 41 s on this host (~100 listening processes,
    user time 0.05 s), so the 30 s default timed out and failed the watch."""

    def setUp(self):
        self.calls, self.real_run = [], nw.run

        def fake(cmd, timeout=30):
            self.calls.append((cmd, timeout))
            if cmd[0] == "lsof" and "-sTCP:LISTEN" in cmd:
                return "p40063\ncamux-server-rs\nn*:8824\n"
            if cmd[0] == "lsof":
                return "p40063\ncamux-server-rs\nn127.0.0.1:8824->127.0.0.1:50000\n"
            if cmd[-1] == "--json" and "serve" not in cmd:
                return '{"Self": {"ID": "me", "DNSName": "me.", "TailscaleIPs": ["100.64.0.1"]}, "Peer": {}}'
            if "serve" in cmd:
                return "{}"
            return "Firewall is disabled. (State = 0)"

        nw.run = fake

    def tearDown(self):
        nw.run = self.real_run

    def test_both_socket_listings_get_the_long_budget(self):
        snap = nw.collect()
        lsof = [t for c, t in self.calls if c[0] == "lsof"]
        self.assertEqual(len(lsof), 2)
        self.assertTrue(all(t == nw.LSOF_TIMEOUT for t in lsof), lsof)
        self.assertGreaterEqual(nw.LSOF_TIMEOUT, 120)
        self.assertIn("lsof_s", snap)
        self.assertEqual([w["port"] for w in snap["wide"]], ["8824"])


class TailnetProbeFails(unittest.TestCase):
    """On 2026-12-26 the tailscale CLI hung on its local API while the tailnet served normally,
    and the whole watch exited 2 with nothing checked."""

    def setUp(self):
        self.real_run = nw.run

        def fake(cmd, timeout=30):
            if cmd[0] == "lsof" and "-sTCP:LISTEN" in cmd:
                return "p40063\ncamux-server-rs\nn*:8824\n"
            if cmd[0] == "lsof":
                return "p40063\ncamux-server-rs\nn127.0.0.1:8824->127.0.0.1:50000\n"
            if cmd[0] == nw.TAILSCALE:
                raise nw.CouldNotRun("tailscale: timed out after 30 seconds")
            return "Firewall is disabled. (State = 0)"

        nw.run = fake

    def tearDown(self):
        nw.run = self.real_run

    def test_the_other_checks_still_run_and_the_gap_is_named(self):
        snap = nw.collect()
        self.assertEqual([w["port"] for w in snap["wide"]], ["8824"])
        self.assertIn("timed out", snap["tailnet_error"])
        self.assertEqual(snap["peers"], {})
        self.assertFalse(snap["serving"])
        # This host's own tailnet address must not read as an unknown client.
        reqs = {"clients": [("100.64.0.1", 50, 0, None)], "peer_ips": set(), "newest": 0, "db": "x"}
        kinds = [r["kind"] for r in nw.evaluate(snap, {"peers": [], "egress": [], "listeners": []}, reqs)]
        self.assertNotIn("UNKNOWN-CLIENT", kinds)
        # A client outside the tailnet is still judged during the gap.
        reqs["clients"] = [("192.168.1.50", 5, 0, None)]
        keys = [r["key"] for r in nw.evaluate(snap, {"peers": [], "egress": [], "listeners": []}, reqs)]
        self.assertIn("client:192.168.1.50", keys)

    def test_a_run_during_the_gap_advances_the_cursor_and_takes_no_first_baseline(self):
        import json, shutil
        state = Path(tempfile.mkdtemp())
        real = (nw.STATE, nw.requests_since, nw.github_nets_from_meta, nw.AMUX)
        nw.STATE = state
        nw.requests_since = lambda since, ips: {"clients": [], "newest": 999.0, "peer_ips": ips, "db": "x"}
        nw.github_nets_from_meta = lambda: []
        nw.AMUX = "/usr/bin/true"  # a listener anomaly must not reach a real send
        saved_argv = sys.argv
        sys.argv = ["network_watch.py"]
        try:
            import io, contextlib
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                self.assertEqual(nw.main(), 2, "with no baseline nothing was compared, so it alerts")
            self.assertIn("baseline deferred", out.getvalue())
            self.assertTrue((state / "tailnet_gap.json").exists(), "the gap start is recorded")
            # Hours later the same gap alerts.
            nw.save("tailnet_gap.json", {"since": time.time() - (nw.TAILNET_GAP_ALERT_H + 1) * 3600})
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(nw.main(), 2, "a long gap alerts")
            self.assertFalse((state / "baseline.json").exists(), "no first baseline without the tailnet")
            self.assertTrue((state / "cursor.json").exists(), "the cursor advances, so a burst is not re-read every run")
            self.assertTrue((state / "seen.json").exists())
            nw.save("baseline.json", {"peers": ["n1"], "listeners": [], "egress": []})
            (state / "tailnet_gap.json").unlink()
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(nw.main(), 4, "with a baseline, a fresh gap is logged, not alerted")
        finally:
            nw.STATE, nw.requests_since, nw.github_nets_from_meta, nw.AMUX = real
            sys.argv = saved_argv
            shutil.rmtree(state, ignore_errors=True)

    def test_a_corrupt_gap_record_or_setting_does_not_break_runs(self):
        state = Path(tempfile.mkdtemp())
        real = nw.STATE
        nw.STATE = state
        try:
            for junk in ("{not json", "[1, 2]", '{"since": "abc"}', '{"since": null}'):
                (state / "tailnet_gap.json").write_text(junk)
                self.assertIsNone(nw.gap_since(), junk)
                self.assertEqual(nw.tailnet_gap_code({"tailnet_error": ""}, record=True), 0, junk)
                (state / "tailnet_gap.json").write_text(junk)
                self.assertEqual(nw.tailnet_gap_code({"tailnet_error": "x"}, record=True), 4, junk)
        finally:
            nw.STATE = real
        for raw, want in (("nan", 6.0), ("inf", 6.0), ("-1", 6.0), ("abc", 6.0), (None, 6.0), ("2", 2.0)):
            self.assertEqual(nw._gap_hours(raw), want, raw)

    def test_tailnet_clients_from_a_gap_are_judged_when_it_ends_and_bursts_are_not_recounted(self):
        snap = {"wide": [], "peers": {}, "egress": {}, "serving": False, "firewall": "off", "tailnet_error": ""}
        base = {"peers": [], "egress": [], "listeners": []}
        reqs = {"clients": [], "peer_ips": {"100.64.0.1"}, "newest": 0, "db": "x",
                "gap_clients": [("100.64.0.1", 9, 0, None), ("100.99.0.7", 3, 400, None), ("192.168.1.9", 2, 0, None)]}
        rows = nw.evaluate(snap, base, reqs)
        self.assertEqual([r["key"] for r in rows], ["client:100.99.0.7"],
                         "only the unknown tailnet client; no burst from the gap's refusals; LAN clients were judged then")

    def test_a_measured_run_clears_the_gap(self):
        state = Path(tempfile.mkdtemp())
        real = nw.STATE
        nw.STATE = state
        try:
            nw.save("tailnet_gap.json", {"since": 1.0})
            self.assertEqual(nw.tailnet_gap_code({"tailnet_error": ""}, record=True), 0)
            self.assertEqual(nw.load("tailnet_gap.json", None), {})
        finally:
            nw.STATE = real

    def test_a_rebaseline_during_the_gap_keeps_the_accepted_peers(self):
        snap = nw.collect()
        new = nw.rebaselined({"peers": ["n1", "n2"], "listeners": [], "egress": []}, snap)
        self.assertEqual(new["peers"], ["n1", "n2"])


if __name__ == "__main__":
    result = unittest.main(exit=False, verbosity=1).result
    sys.exit(0 if result.wasSuccessful() else 1)
