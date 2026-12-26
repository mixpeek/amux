#!/usr/bin/env python3
"""Put a ledger that was split across two files back into one chain.

On 2026-12-25 `_amux_ledger` was moved into amux-history.db and an empty one
was made in amux.db so writes could go on. Its guards, its legal holds and the
trigger that records each policy decision are triggers in amux.db, and a SQLite
trigger cannot reach another file, so the ledger lives in amux.db. The new rows
started again at seq 1, chained to the prune anchor and not to the last row, so
/api/ledger/verify answers chain_ok=false.

What this does, in short transactions, with the server running:
  1. Copies the newest history rows into amux.db first. SQLite then numbers the
     server's next row after them, and the server seals it to the real head.
  2. Copies the rest, newest to oldest, seq and hashes unchanged.
  3. Moves the rows written in between to the end, unsealed and a piece at a
     time, so the server seals them into the chain. Their event ids and contents do not change;
     their seq and hash do. `_amux_ledger_rejoined` keeps the seq and hashes
     each had, so /api/ledger/verify can still check the checkpoints signed on
     them, and a `ledger.rejoined` row per piece commits to its list by a digest.
  4. Compares every history row with its copy.

The history copy is left alone. Without --apply it only reports.

  scripts/ledger-rejoin.py                       # what would be done
  scripts/ledger-rejoin.py --apply               # do it
  scripts/ledger-rejoin.py --home DIR --apply    # on a copy
"""

import argparse
import contextlib
import hashlib
import os
import sqlite3
import subprocess
import sys
import time
import uuid

T = "_amux_ledger"


def one(c, sql, args=()):
    return c.execute(sql, args).fetchone()


def fail(msg):
    sys.exit(f"ledger-rejoin: refused: {msg}")


def drain(c):
    """Move committed pages into the database. PASSIVE never blocks a writer. Waits while over about 1 GB is left."""
    while True:
        _, log, done = one(c, "PRAGMA main.wal_checkpoint(PASSIVE)")
        if log - done < 250_000:
            return
        time.sleep(1)


class TooLong(Exception):
    pass


@contextlib.contextmanager
def short(c, cap_s):
    """One write transaction. Rolled back, raising TooLong, when its statements pass cap_s: the server gives up on a
    write after waiting 5 s. A single stalled disk read or the commit itself cannot be cut short."""
    c.execute("BEGIN IMMEDIATE")
    end = time.time() + cap_s
    c.set_progress_handler(lambda: time.time() > end, 200)
    try:
        yield
        c.set_progress_handler(None, 0)
        c.execute("COMMIT")
    except BaseException as e:
        c.set_progress_handler(None, 0)
        if c.in_transaction:
            c.execute("ROLLBACK")
        if isinstance(e, sqlite3.OperationalError) and "interrupted" in str(e):
            raise TooLong from None
        raise


def warm(path):
    """Read the file once so its pages are in memory. The ledger's index entries land all over the file, and on a
    busy disk each cold page is a read that every write on the server waits for (90% of the lock time on 2026-12-25).
    In a process of its own: closing the file in this one would drop SQLite's locks on it."""
    subprocess.run(["cat", path], stdout=subprocess.DEVNULL, check=True)


def main():
    ap = argparse.ArgumentParser(description="Rejoin a ledger split across amux.db and amux-history.db")
    ap.add_argument("--home", default=os.environ.get("AMUX_HOME", os.path.expanduser("~/.amux")))
    ap.add_argument("--apply", action="store_true", help="change the database (default: report)")
    ap.add_argument("--batch", type=int, default=5000, help="most rows per transaction")
    ap.add_argument("--hold-ms", type=float, default=150, help="aim for transactions this short; the server's writes wait for each one")
    ap.add_argument("--max-hold-ms", type=float, default=1500, help="roll a transaction back and retry it smaller past this")
    ap.add_argument("--pause", type=float, default=0.1, help="seconds between transactions, for the server's writes")
    a = ap.parse_args()

    db, hist = os.path.join(a.home, "amux.db"), os.path.join(a.home, "amux-history.db")
    for p in (db, hist):
        if not os.path.exists(p):
            fail(f"{p} does not exist")
    c = sqlite3.connect(db, isolation_level=None, timeout=60)
    c.execute("ATTACH DATABASE ? AS history", (hist,))
    c.execute("PRAGMA main.synchronous=NORMAL")
    c.execute("PRAGMA main.cache_size=-524288")
    # A commit past the WAL limit also copies pages into the database and syncs
    # it. `drain` does that between transactions, where no write waits for it.
    c.execute("PRAGMA wal_autocheckpoint=0")
    for s in ("main", "history"):
        if not one(c, f"SELECT 1 FROM {s}.sqlite_master WHERE type='table' AND name=?", (T,)):
            fail(f"no {T} in {s}; nothing is split")

    if not one(c, "SELECT 1 FROM main.sqlite_master WHERE type='table' AND name='_amux_ledger_rejoined'"):
        fail("no _amux_ledger_rejoined table: the server that checks rejoined rows is not running yet")

    cols = [r[1] for r in c.execute(f"PRAGMA main.table_info({T})")]
    theirs = [r[1] for r in c.execute(f"PRAGMA history.table_info({T})")]
    if set(cols) != set(theirs):
        fail(f"the two tables differ in columns: {sorted(set(cols) ^ set(theirs))}")
    names, marks = ",".join(cols), ",".join("?" * len(cols))

    upto, anchor_hash = one(c, "SELECT upto_seq, anchor_hash FROM main._amux_ledger_anchor WHERE id=1")
    lo, hi = one(c, f"SELECT (SELECT MIN(seq) FROM history.{T}), (SELECT MAX(seq) FROM history.{T})")
    if lo is None:
        fail("the history ledger is empty")
    first_prev = one(c, f"SELECT prev_hash FROM history.{T} WHERE seq=?", (lo,))[0]
    if lo <= upto or first_prev != anchor_hash:
        fail(f"the history starts at seq {lo} and does not follow the prune anchor ({upto})")
    if one(c, f"SELECT 1 FROM history.{T} WHERE hash IS NULL LIMIT 1"):
        fail("the history has unsealed rows")
    if one(c, "SELECT 1 FROM main._amux_ledger_holds WHERE lifted_at IS NULL LIMIT 1"):
        fail("a legal hold is active; moving held rows needs the owner")
    n_fork = one(c, f"SELECT COUNT(*) FROM main.{T} WHERE seq < ?", (lo,))[0]
    print(f"history: seq {lo}..{hi}; rows written in between: {n_fork}; prune anchor: {upto}", flush=True)
    if not a.apply:
        print("report only; pass --apply to change the database")
        return

    # 1 and 2: newest first. OR IGNORE makes a second run carry on from the first.
    t0, top, copied = time.time(), hi, 0
    said, drained, size, longest, waiting, retried = t0, t0, min(a.batch, 200), 0.0, [], 0
    warm(db)
    warmed = time.time()
    while waiting or top >= lo:
        if not waiting:
            low = max(lo, top - 19_999)
            waiting = c.execute(f"SELECT {names} FROM history.{T} WHERE seq BETWEEN ? AND ? ORDER BY seq DESC", (low, top)).fetchall()
            top = low - 1
            continue
        rows = waiting[:size]
        # The server chains an unsealed row to the last sealed one. Copy nothing
        # while a row in between waits, or it would be chained to the history.
        unsealed = False
        try:
            with short(c, a.max_hold_ms / 1000):
                held = time.time()
                if one(c, f"SELECT 1 FROM main.{T} WHERE hash IS NULL AND seq < ? LIMIT 1", (lo,)):
                    unsealed = True
                else:
                    n = max(0, c.executemany(f"INSERT OR IGNORE INTO main.{T} ({names}) VALUES ({marks})", rows).rowcount)
        except TooLong:
            retried += 1
            longest = max(longest, time.time() - held)
            size = max(20, len(rows) // 4)
            warm(db)
            warmed = time.time()
            continue
        if unsealed:
            if copied or time.time() - t0 > 120:
                fail("rows in between are still unsealed; GET /api/ledger/verify seals them, then run this again")
            time.sleep(0.2)
            continue
        copied += n
        held = time.time() - held
        longest = max(longest, held)
        size = int(max(50, min(a.batch, size * min(2.0, a.hold_ms / 1000 / max(held, 0.001)))))
        del waiting[:len(rows)]
        if held / len(rows) > 0.0003 and time.time() - warmed > 15:
            warm(db)
            warmed = time.time()
        if time.time() - drained > 5:
            drain(c)
            drained = time.time()
        if time.time() - said > 15:
            said = time.time()
            print(f"  copied {copied} of about {hi - lo + 1} ({copied / (said - t0):.0f} rows/s, longest transaction {longest * 1000:.0f} ms)", flush=True)
        # After a slow step, let the writes that waited for it through before taking the lock again.
        time.sleep(max(a.pause, 2 * held))
    drain(c)
    print(f"copied {copied} rows in {time.time() - t0:.0f}s, longest transaction {longest * 1000:.0f} ms, "
          f"{retried} cut short and retried", flush=True)

    # 3: the rows below the history's first seq can only be the ones in between, and no more are added: the server
    # numbers its rows after the history now. They go in pieces, oldest first, so no piece holds the lock for long and
    # a run that stops part way carries on. Each piece is a rejoin of its own, with its own list and ledger row.
    chain = f"SELECT seq, event_id, prev_hash, hash FROM main.{T} WHERE seq < ? ORDER BY seq"
    fork = c.execute(chain, (lo,)).fetchall()
    broken = next((r[0] for p, r in zip([None] + fork, fork) if r[3] is None or (p and r[2] != p[3])), None)
    if broken is not None:
        fail(f"the rows in between are not one sealed chain (seq {broken}); none were moved")
    body = ",".join(k for k in cols if k not in ("seq", "prev_hash", "hash"))
    moved, pieces, size, longest, short_tries = 0, 0, min(a.batch, 200), 0.0, 0
    warm(db)
    warmed = time.time()
    while moved < len(fork):
        piece = fork[moved:moved + size]
        last, held = piece[-1][0], time.time()
        try:
            with short(c, a.max_hold_ms / 1000):
                held = time.time()
                if c.execute(chain + " LIMIT ?", (lo, len(piece))).fetchall() != piece:
                    fail(f"the rows in between changed while they were being moved (up to seq {last}); this piece was rolled back")
                rejoin = uuid.uuid4().hex
                c.executemany("INSERT INTO main._amux_ledger_rejoined (rejoin_id, old_seq, event_id, prev_hash, hash) VALUES (?,?,?,?,?)",
                              ((rejoin, *r) for r in piece))
                # The same line as rejoined_line in api/ledger.rs.
                digest = hashlib.sha256("".join("\x1e".join(map(str, r)) + "\n" for r in piece).encode()).hexdigest()
                c.execute(f"CREATE TEMP TABLE fork AS SELECT {body}, seq AS old_seq FROM main.{T} WHERE seq <= ?", (last,))
                c.execute("INSERT OR REPLACE INTO main._amux_ledger_prune_gate (id, upto_seq) VALUES (1, ?)", (last,))
                gone = c.execute(f"DELETE FROM main.{T} WHERE seq <= ?", (last,)).rowcount
                c.execute("DELETE FROM main._amux_ledger_prune_gate WHERE id=1")
                back = c.execute(f"INSERT INTO main.{T} ({body}) SELECT {body} FROM temp.fork ORDER BY old_seq").rowcount
                c.execute("DROP TABLE temp.fork")
                if not gone == back == len(piece):
                    fail(f"moved {back} rows and removed {gone}, expected {len(piece)}; this piece was rolled back")
                c.execute(
                    f"INSERT INTO main.{T} (event_id, ts, kind, actor, action, resource, input_hash, output_hash, outcome) VALUES (?,?,?,?,?,?,?,?,?)",
                    (f"rejoin:{rejoin}", int(time.time() * 1000), "ledger.rejoined", "owner", "ledger.rejoin",
                     f"rows:{len(piece)}", piece[-1][3], digest, "ok"))
        except TooLong:
            short_tries += 1
            longest = max(longest, time.time() - held)
            if short_tries >= 40:
                fail(f"the disk is too busy: {moved} of {len(fork)} rows in between were moved; run this again when it is quieter")
            size = max(20, len(piece) // 4)
            time.sleep(2)
            warm(db)
            warmed = time.time()
            continue
        held = time.time() - held
        longest = max(longest, held)
        moved, pieces = moved + len(piece), pieces + 1
        size = int(max(20, min(a.batch, size * min(2.0, a.hold_ms / 1000 / max(held, 0.001)))))
        if held > 1 and time.time() - warmed > 15:
            warm(db)
            warmed = time.time()
        drain(c)
        time.sleep(max(a.pause, 2 * held))
    print(f"moved {moved} rows to the end of the chain in {pieces} pieces, longest transaction {longest * 1000:.0f} ms, "
          f"{short_tries} cut short and retried", flush=True)

    # 4: every history row, with its hash, is in the main file.
    missing = 0
    for low in range(lo, hi + 1, 200_000):
        missing += one(c, f"""SELECT COUNT(*) FROM history.{T} h LEFT JOIN main.{T} m ON m.seq = h.seq
                              WHERE h.seq BETWEEN ? AND ? AND (m.hash IS NOT h.hash OR m.event_id IS NOT h.event_id)""",
                       (low, low + 199_999))[0]
    print(f"history rows without an identical copy: {missing} (of seq {lo}..{hi})")
    if missing:
        sys.exit(1)
    print("next: /api/ledger/verify should answer chain_ok=true once the server has sealed the moved rows")


if __name__ == "__main__":
    main()
