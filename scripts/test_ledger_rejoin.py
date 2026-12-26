#!/usr/bin/env python3
"""scripts/ledger-rejoin.py on a ledger split the way 2026-12-25 split it.

The schema is the repository's own ledger migrations, so the append-only
guards the repair works under are the real ones. The chain is checked here
with the server's rule: each row's prev_hash is the hash of the row before it.
"""
import hashlib
import importlib.util
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
MIG = os.path.join(HERE, "..", "crates", "amux-server", "migrations")
TOOL = os.path.join(HERE, "ledger-rejoin.py")
T = "_amux_ledger"


def statements(sql):
    buf = ""
    for line in sql.splitlines(True):
        buf += line
        if sqlite3.complete_statement(buf):
            yield buf
            buf = ""


REAL = False   # Signed switches to the server's own hash


def digest(b):
    return hashlib.sha256(b).hexdigest()


def row_hash(c, prev, seq, ev):
    """`row_hash` in api/ledger.rs, over the 20 columns every row has."""
    if not REAL:
        return f"h{seq}:{ev}"
    r = c.execute(f"SELECT seq, event_id, ts, kind, trace_id, parent_event_id, actor, claimed, on_behalf_of, authority, "
                  f"policy_version, action, resource, input_hash, output_hash, decision, outcome, cost_microusd, "
                  f"source_table, source_id FROM {T} WHERE seq=?", (seq,)).fetchone()
    return digest((prev + "".join("\x1e" + ("\x00" if v is None else str(v)) for v in r)).encode())


def seal(c):
    """What the server's sealer does, by default with a readable stand-in for the hash."""
    last = c.execute(f"SELECT hash FROM {T} WHERE hash IS NOT NULL ORDER BY seq DESC LIMIT 1").fetchone()
    prev = last[0] if last else c.execute("SELECT anchor_hash FROM _amux_ledger_anchor").fetchone()[0]
    for seq, ev in c.execute(f"SELECT seq, event_id FROM {T} WHERE hash IS NULL ORDER BY seq").fetchall():
        h = row_hash(c, prev, seq, ev)
        c.execute(f"UPDATE {T} SET prev_hash=?, hash=? WHERE seq=?", (prev, h, seq))
        prev = h


def add(c, *events):
    for e in events:
        c.execute(f"INSERT INTO {T} (event_id, ts, kind) VALUES (?, 1, 't')", (e,))
    seal(c)


class Split(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.db = os.path.join(self.dir.name, "amux.db")
        self.hist = os.path.join(self.dir.name, "amux-history.db")
        c = self.c = sqlite3.connect(self.db, isolation_level=None)
        c.execute("PRAGMA synchronous=OFF")
        c.execute("CREATE TABLE _amux_policy_receipts (id TEXT, created_at TEXT, actor TEXT, rationale TEXT, "
                  "rule_id TEXT, action TEXT, resource TEXT, effect TEXT, trust TEXT, cost_microusd INTEGER)")
        for name in ("0161_ledger", "0162_trace", "0167_audit_governance", "0212_ledger_client", "20261226010212_ledger_rejoined"):
            with open(os.path.join(MIG, name + ".sql")) as f:
                sql = f.read()
            # A column the server adds itself (db/migrate.rs), named in a comment.
            for line in sql.splitlines():
                if line.startswith(f"-- ADDCOL: {T} "):
                    c.execute(f"ALTER TABLE {T} ADD COLUMN {line.split(None, 3)[3]}")
            for s in statements(sql):
                if "ledger" in s:
                    c.execute(s)
        add(c, *[f"old{i}" for i in range(12)])
        # Pruned up to 4, as retention had: the history does not start at 1.
        at4 = c.execute(f"SELECT hash FROM {T} WHERE seq=4").fetchone()[0]
        c.execute("INSERT INTO _amux_ledger_prune_gate VALUES (1, 4)")
        c.execute(f"DELETE FROM {T} WHERE seq <= 4")
        c.execute("DELETE FROM _amux_ledger_prune_gate")
        c.execute("UPDATE _amux_ledger_anchor SET upto_seq=4, anchor_hash=?", (at4,))
        create = c.execute("SELECT sql FROM sqlite_master WHERE type='table' AND name=?", (T,)).fetchone()[0]
        guards = [r[0] for r in c.execute("SELECT sql FROM sqlite_master WHERE type='trigger' AND tbl_name=?", (T,))]
        c.execute("ATTACH ? AS history", (self.hist,))
        c.execute(create.replace(T, "history." + T, 1))
        c.execute(f"INSERT INTO history.{T} SELECT * FROM main.{T}")
        c.execute(f"DROP TABLE main.{T}")
        c.execute(create)
        for g in guards:
            c.execute(g)
        c.execute("DETACH history")
        add(c, "new0", "new1", "new2")

    def tearDown(self):
        self.c.close()
        self.dir.cleanup()

    def run_tool(self, *args):
        return subprocess.run([sys.executable, TOOL, "--home", self.dir.name, "--batch", "3", "--pause", "0", *args],
                              capture_output=True, text=True)

    def rows(self):
        return self.c.execute(f"SELECT seq, event_id, prev_hash, hash FROM {T} ORDER BY seq").fetchall()

    def broken_link(self):
        prev = self.c.execute("SELECT anchor_hash FROM _amux_ledger_anchor").fetchone()[0]
        for seq, _, p, h in self.rows():
            if p != prev:
                return seq
            prev = h
        return None


class Rejoin(Split):
    def test_one_chain_again_with_every_row(self):
        self.assertEqual(self.c.execute(f"SELECT MIN(seq) FROM {T}").fetchone()[0], 1, "the fork restarts at 1")
        r = self.run_tool("--apply")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        add(self.c, "after")
        self.assertIsNone(self.broken_link())
        events = [e for _, e, _, _ in self.rows()]
        self.assertEqual(events[:8], [f"old{i}" for i in range(4, 12)])
        self.assertEqual(events[8:11], ["new0", "new1", "new2"])
        self.assertTrue(events[11].startswith("rejoin:"))
        self.assertEqual(events[12:], ["after"])
        self.assertEqual([s for s, *_ in self.rows()], list(range(5, 18)))
        self.assertEqual(self.c.execute(f"SELECT resource, input_hash FROM {T} WHERE kind='ledger.rejoined'").fetchone(),
                         ("rows:3", "h3:new2"))

    def test_the_old_seq_and_hashes_are_kept_and_committed_to(self):
        self.run_tool("--apply")
        kept = self.c.execute("SELECT old_seq, event_id, prev_hash, hash FROM _amux_ledger_rejoined ORDER BY old_seq").fetchall()
        self.assertEqual(kept, [(1, "new0", "h4:old3", "h1:new0"), (2, "new1", "h1:new0", "h2:new1"), (3, "new2", "h2:new1", "h3:new2")])
        want = digest("".join("\x1e".join(map(str, k)) + "\n" for k in kept).encode())
        self.assertEqual(self.c.execute(f"SELECT output_hash FROM {T} WHERE kind='ledger.rejoined'").fetchone(), (want,))
        for sql in ("DELETE FROM _amux_ledger_rejoined", "UPDATE _amux_ledger_rejoined SET hash='x'"):
            with self.assertRaises(sqlite3.DatabaseError):
                self.c.execute(sql)

    def test_moved_in_pieces_each_with_its_own_record(self):
        self.assertEqual(self.run_tool("--apply", "--batch", "2").returncode, 0)
        seal(self.c)
        self.assertIsNone(self.broken_link())
        self.assertEqual([e for _, e, _, _ in self.rows() if e.startswith("new")], ["new0", "new1", "new2"])
        self.assertEqual(self.c.execute(f"SELECT resource, input_hash FROM {T} WHERE kind='ledger.rejoined' ORDER BY seq").fetchall(),
                         [("rows:2", "h2:new1"), ("rows:1", "h3:new2")])
        self.assertEqual(self.c.execute("SELECT COUNT(DISTINCT rejoin_id), COUNT(*) FROM _amux_ledger_rejoined").fetchone(), (2, 3))

    def test_stopped_between_pieces_a_second_run_moves_the_rest(self):
        with subprocess.Popen([sys.executable, TOOL, "--home", self.dir.name, "--batch", "1", "--pause", "1", "--apply"],
                              stdout=subprocess.DEVNULL) as p:
            while p.poll() is None and not self.c.execute("SELECT 1 FROM _amux_ledger_rejoined").fetchone():
                time.sleep(0.05)
            p.kill()
        seal(self.c)
        self.assertIsNotNone(self.c.execute(f"SELECT 1 FROM {T} WHERE seq < 5").fetchone(), "stopped before the last piece")
        r = self.run_tool("--apply")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        seal(self.c)
        self.assertIsNone(self.broken_link())
        self.assertEqual([e for _, e, _, _ in self.rows() if e.startswith("new")], ["new0", "new1", "new2"])
        self.assertEqual(self.c.execute("SELECT COUNT(DISTINCT rejoin_id), COUNT(*) FROM _amux_ledger_rejoined").fetchone(), (2, 3))

    def test_a_row_the_server_has_not_sealed_yet_is_waited_for(self):
        self.c.execute(f"INSERT INTO {T} (event_id, ts, kind) VALUES ('late', 1, 't')")
        with subprocess.Popen([sys.executable, TOOL, "--home", self.dir.name, "--pause", "0", "--apply"],
                              stdout=subprocess.PIPE, text=True) as p:
            p.stdout.readline()
            time.sleep(0.5)
            self.assertIsNone(self.c.execute(f"SELECT 1 FROM {T} WHERE event_id='old11'").fetchone(), "nothing is copied while it waits")
            seal(self.c)
            self.assertEqual(p.wait(60), 0)
        seal(self.c)
        self.assertIsNone(self.broken_link())
        self.assertEqual(self.c.execute("SELECT hash FROM _amux_ledger_rejoined WHERE event_id='late'").fetchone(), ("h4:late",))

    def test_refused_before_the_server_that_checks_it(self):
        self.c.execute("DROP TABLE _amux_ledger_rejoined")
        before = self.rows()
        self.assertIn("_amux_ledger_rejoined", self.run_tool("--apply").stderr)
        self.assertEqual(self.rows(), before)

    def test_a_transaction_that_runs_long_is_undone_and_let_go(self):
        spec = importlib.util.spec_from_file_location("rejoin", TOOL)
        tool = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(tool)
        before = self.rows()
        many = f"INSERT INTO {T} (event_id, ts, kind) WITH n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 5000) SELECT 'x' || i, 1, 't' FROM n"
        with self.assertRaises(tool.TooLong):
            with tool.short(self.c, 0):
                self.c.execute(many)
        self.assertFalse(self.c.in_transaction)
        self.assertEqual(self.rows(), before)
        with tool.short(self.c, 60):
            self.c.execute(many)
        self.assertEqual(len(self.rows()), len(before) + 5000)

    def test_the_guards_are_closed_afterwards(self):
        self.run_tool("--apply")
        with self.assertRaises(sqlite3.DatabaseError):
            self.c.execute(f"DELETE FROM {T} WHERE seq=5")

    def test_a_report_changes_nothing(self):
        before = self.rows()
        self.assertEqual(self.run_tool().returncode, 0)
        self.assertEqual(self.rows(), before)

    def test_a_second_run_changes_nothing(self):
        self.run_tool("--apply")
        seal(self.c)
        before = self.rows()
        self.assertEqual(self.run_tool("--apply").returncode, 0)
        self.assertEqual(self.rows(), before)

    def test_refused_under_a_legal_hold(self):
        self.c.execute("INSERT INTO _amux_ledger_holds (id, name, placed_by, placed_at) VALUES ('h','h','owner',1)")
        before = self.rows()
        r = self.run_tool("--apply")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("legal hold", r.stderr)
        self.assertEqual(self.rows(), before)

    def test_refused_when_the_history_is_not_this_chain(self):
        self.c.execute("UPDATE _amux_ledger_anchor SET anchor_hash='other'")
        self.assertIn("prune anchor", self.run_tool("--apply").stderr)

    def test_the_split_refuses_a_table_a_trigger_depends_on(self):
        spec = importlib.util.spec_from_file_location("split", os.path.join(HERE, "split-history-db.py"))
        split = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(split)
        split.log = lambda _m: None
        self.c.execute("CREATE TABLE free (id INTEGER PRIMARY KEY)")
        self.c.execute("INSERT INTO free VALUES (1)")
        self.c.execute("ATTACH ? AS history", (os.path.join(self.dir.name, "other.db"),))
        for table in (T, "_amux_policy_receipts", "free"):
            split.move_table(self.c, table)
        self.assertEqual([r[0] for r in self.c.execute("SELECT name FROM history.sqlite_master WHERE type='table'")], ["free"])


class Signed(Split):
    """Real hashes and real signatures, read by `amux ledger verify` as an auditor would."""

    def setUp(self):
        global REAL
        REAL = True
        from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
        self.key = Ed25519PrivateKey.generate()
        self.cps = []
        super().setUp()
        self.c.execute("ATTACH ? AS history", (self.hist,))
        self.sign(*self.c.execute(f"SELECT seq, hash FROM history.{T} WHERE seq=11").fetchone())
        self.c.execute("DETACH history")
        self.sign_head()      # on the fork: seq 3, after 11

    def tearDown(self):
        global REAL
        REAL = False
        super().tearDown()

    def sign_head(self):
        self.sign(*self.c.execute(f"SELECT seq, hash FROM {T} WHERE hash IS NOT NULL ORDER BY seq DESC LIMIT 1").fetchone())

    def sign(self, seq, head):
        pk = self.key.public_key().public_bytes_raw().hex()
        cp = {"host_id": "h", "seq": seq, "head_hash": head, "ts": 1, "n_rows": 1, "public_key": pk,
              "prev_checkpoint_hash": self.cps[-1]["checkpoint_hash"] if self.cps else "genesis"}
        m = "amux-ledger-checkpoint-v1\n" + "\n".join(f"{k}={cp[k]}" for k in (
            "host_id", "seq", "head_hash", "ts", "n_rows", "prev_checkpoint_hash", "public_key"))
        cp.update(signature=self.key.sign(m.encode()).hex(), checkpoint_hash=digest(m.encode()))
        self.cps.append(cp)

    def audit(self):
        f = os.path.join(self.dir.name, "cps.jsonl")
        with open(f, "w") as out:
            out.writelines(json.dumps(c) + "\n" for c in self.cps)
        r = subprocess.run([os.path.join(HERE, "..", "amux"), "ledger", "verify", "--against", f, "--db", self.db, "--json",
                            "--pubkey", self.cps[0]["public_key"]], capture_output=True, text=True,
                           env={**os.environ, "AMUX_API": "http://127.0.0.1:9"})
        self.assertTrue(r.stdout.strip().startswith("{"), r.stdout + r.stderr)
        return json.loads(r.stdout)["hosts"]["h"]

    def test_checkpoints_signed_on_the_fork_still_verify(self):
        self.assertFalse(self.audit()["ok"], "split, so it cannot verify")
        self.assertEqual(self.run_tool("--apply").returncode, 0)
        seal(self.c)
        h = self.audit()
        self.assertTrue(h["ok"], h)
        self.assertEqual(h["ledger"]["rejoined_rows"], 3)
        self.sign_head()
        self.assertTrue(self.audit()["ok"])

    def test_checkpoints_signed_on_the_fork_verify_when_it_moved_in_pieces(self):
        add(self.c, "new3")
        self.sign_head()
        self.assertEqual(self.run_tool("--apply", "--batch", "1").returncode, 0)
        seal(self.c)
        self.sign_head()
        h = self.audit()
        self.assertTrue(h["ok"], h)
        self.assertEqual((h["ledger"]["rejoined_rows"], len(self.cps)), (4, 4))

    def test_a_seq_that_goes_back_with_no_record_of_a_rejoin_fails(self):
        self.run_tool("--apply")
        seal(self.c)
        self.c.execute("DROP TRIGGER amux_ledger_rejoined_no_delete")
        self.c.execute("DELETE FROM _amux_ledger_rejoined")
        self.assertIn("backwards", self.audit()["first_bad"]["reason"])


if __name__ == "__main__":
    unittest.main()
