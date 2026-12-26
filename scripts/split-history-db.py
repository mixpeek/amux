#!/usr/bin/env python3
"""Split high-volume append-only tables into amux-history.db.

Run while the server is STOPPED (or tolerant of brief locking).
This script:
  1. Opens amux.db
  2. Creates amux-history.db with the same schemas
  3. Moves rows in batches (100k at a time)
  4. Drops the original tables from main
  5. VACUUMs main to reclaim the freed space

Tables moved (Phase 1, clean splits with no cross-DB triggers):
  - token_ledger       (~2.7M rows)
  - session_events     (~1.4M rows)
  - _amux_state_events (~1.0M rows)
  - _amux_request_log  (~12.4M rows)

A table that a trigger in amux.db is on, or names, is refused: a SQLite trigger
cannot reach another file. That is what keeps _amux_ledger (its append-only
guards and legal holds), _amux_policy_receipts (each one writes a ledger row)
and cmd_history (message search) in amux.db. The ledger was moved on 2026-12-25
and began a second chain; scripts/ledger-rejoin.py repairs that.

After running, the server must ATTACH amux-history.db on every connection.
The Rust code change for that is in db/mod.rs (attach_history_if_exists).
"""

import re
import sqlite3
import sys
import os
import time

AMUX_HOME = os.environ.get("AMUX_HOME", os.path.expanduser("~/.amux"))
MAIN_DB = os.path.join(AMUX_HOME, "amux.db")
HISTORY_DB = os.path.join(AMUX_HOME, "amux-history.db")
BATCH_SIZE = 100_000

# Phase 1: tables with zero cross-table JOINs and no triggers that reference
# tables staying in main.
TABLES_TO_MOVE = [
    "token_ledger",
    "session_events",
    "_amux_state_events",
    "_amux_request_log",
]


def log(msg):
    ts = time.strftime("%Y-%m-%d %H:%M:%S")
    print(f"{ts} [split] {msg}", flush=True)


def get_table_schema(conn, table):
    """Get CREATE TABLE and CREATE INDEX statements for a table."""
    row = conn.execute(
        "SELECT sql FROM sqlite_master WHERE type='table' AND name=?", (table,)
    ).fetchone()
    if not row:
        return None, []
    create_table = row[0]

    indexes = []
    for idx_row in conn.execute(
        "SELECT sql FROM sqlite_master WHERE type='index' AND tbl_name=? AND sql IS NOT NULL",
        (table,),
    ):
        indexes.append(idx_row[0])

    return create_table, indexes


def triggers_tied_to(conn, table):
    """The main-file triggers that are on `table` or name it in their body."""
    word = re.compile(rf"(?<!\w){re.escape(table)}(?!\w)")
    return [
        name
        for name, on, sql in conn.execute("SELECT name, tbl_name, sql FROM main.sqlite_master WHERE type='trigger'")
        if on == table or word.search(sql or "")
    ]


def move_table(conn, table):
    """Move a table from main to history database."""
    create_sql, index_sqls = get_table_schema(conn, table)
    if not create_sql:
        log(f"  {table}: not found in main, skipping")
        return
    tied = triggers_tied_to(conn, table)
    if tied:
        log(f"  {table}: REFUSED, it must stay in the main file: triggers {', '.join(tied)}")
        return

    # Check if already in history
    existing = conn.execute(
        "SELECT COUNT(*) FROM history.sqlite_master WHERE type='table' AND name=?",
        (table,),
    ).fetchone()[0]

    main_count = conn.execute(f'SELECT COUNT(*) FROM main."{table}"').fetchone()[0]

    if existing:
        hist_count = conn.execute(
            f'SELECT COUNT(*) FROM history."{table}"'
        ).fetchone()[0]
        if hist_count > 0 and main_count == 0:
            log(f"  {table}: already moved ({hist_count} rows in history, 0 in main)")
            return
        if hist_count > 0:
            log(
                f"  {table}: history has {hist_count} rows, main has {main_count}. "
                f"Skipping to avoid duplicates. Drop main.{table} manually if the data is redundant."
            )
            return
    else:
        # Create the table in history with the same schema
        history_create = create_sql.replace(
            f"CREATE TABLE {table}", f"CREATE TABLE history.{table}", 1
        )
        # Handle quoted names
        if f'CREATE TABLE "{table}"' in create_sql:
            history_create = create_sql.replace(
                f'CREATE TABLE "{table}"', f'CREATE TABLE history."{table}"', 1
            )
        conn.execute(history_create)
        log(f"  {table}: created in history db")

        # Create indexes. SQLite syntax for attached databases:
        #   CREATE INDEX schema.idx_name ON table_name(col)
        # Schema prefix on the INDEX name, bare table name in ON clause.
        for idx_sql in index_sqls:
            hist_idx = idx_sql.replace("CREATE INDEX ", "CREATE INDEX IF NOT EXISTS history.", 1)
            hist_idx = hist_idx.replace(
                "CREATE UNIQUE INDEX ", "CREATE UNIQUE INDEX IF NOT EXISTS history.", 1
            )
            try:
                conn.execute(hist_idx)
            except sqlite3.OperationalError as e:
                log(f"  {table}: index warning: {e}")

    if main_count == 0:
        log(f"  {table}: empty in main, nothing to move")
        return

    log(f"  {table}: moving {main_count} rows in batches of {BATCH_SIZE}")
    moved = 0
    t0 = time.time()

    # Get the rowid range
    min_rowid = conn.execute(f'SELECT MIN(rowid) FROM main."{table}"').fetchone()[0]
    max_rowid = conn.execute(f'SELECT MAX(rowid) FROM main."{table}"').fetchone()[0]

    if min_rowid is None:
        log(f"  {table}: no rows to move")
        return

    cursor = min_rowid
    while cursor <= max_rowid:
        batch_end = cursor + BATCH_SIZE - 1
        conn.execute("BEGIN")
        conn.execute(
            f'INSERT INTO history."{table}" SELECT * FROM main."{table}" '
            f"WHERE rowid BETWEEN ? AND ?",
            (cursor, batch_end),
        )
        conn.execute("COMMIT")
        batch_moved = conn.execute(
            f'SELECT COUNT(*) FROM main."{table}" WHERE rowid BETWEEN ? AND ?',
            (cursor, batch_end),
        ).fetchone()[0]
        moved += batch_moved
        cursor = batch_end + 1

        elapsed = time.time() - t0
        rate = moved / elapsed if elapsed > 0 else 0
        pct = (moved / main_count * 100) if main_count > 0 else 100
        log(f"  {table}: {moved}/{main_count} ({pct:.0f}%) {rate:.0f} rows/s")

    hist_count = conn.execute(f'SELECT COUNT(*) FROM history."{table}"').fetchone()[0]
    if hist_count < main_count:
        log(
            f"  {table}: MISMATCH! history={hist_count} main={main_count}. "
            f"NOT dropping main table."
        )
        return

    conn.execute(f'DROP TABLE main."{table}"')
    elapsed = time.time() - t0
    log(f"  {table}: done. Moved {moved} rows in {elapsed:.1f}s, dropped from main")


def main():
    if not os.path.exists(MAIN_DB):
        print(f"Database not found: {MAIN_DB}", file=sys.stderr)
        sys.exit(1)

    log(f"Main DB: {MAIN_DB}")
    log(f"History DB: {HISTORY_DB}")

    # Check main DB size
    main_size_mb = os.path.getsize(MAIN_DB) // (1024 * 1024)
    log(f"Main DB size: {main_size_mb} MB")

    # Open main DB with explicit transaction control (isolation_level=None
    # disables Python's implicit transactions, which hold locks across commits)
    conn = sqlite3.connect(MAIN_DB, isolation_level=None)
    conn.execute("PRAGMA journal_mode=WAL")
    conn.execute("PRAGMA synchronous=NORMAL")
    conn.execute("PRAGMA busy_timeout=30000")

    # Attach history DB (creates it if it doesn't exist)
    conn.execute(f"ATTACH DATABASE '{HISTORY_DB}' AS history")
    conn.execute("PRAGMA history.journal_mode=WAL")
    conn.execute("PRAGMA history.synchronous=NORMAL")

    log(f"Moving tables: {', '.join(TABLES_TO_MOVE)}")

    for table in TABLES_TO_MOVE:
        log(f"Processing {table}...")
        move_table(conn, table)

    log("All tables moved. Checking sizes...")

    # Report sizes
    new_main_size = os.path.getsize(MAIN_DB) // (1024 * 1024)
    hist_size = os.path.getsize(HISTORY_DB) // (1024 * 1024) if os.path.exists(HISTORY_DB) else 0
    log(f"Main DB: {main_size_mb} MB -> {new_main_size} MB (logical, before VACUUM)")
    log(f"History DB: {hist_size} MB")

    # Check free pages
    page_info = conn.execute(
        "SELECT page_count, freelist_count, page_size FROM "
        "pragma_page_count(), pragma_freelist_count(), pragma_page_size()"
    ).fetchone()
    free_mb = (page_info[1] * page_info[2]) // (1024 * 1024)
    log(f"Main DB free pages: {page_info[1]} ({free_mb} MB reclaimable with VACUUM)")

    if "--vacuum" in sys.argv:
        log("Running VACUUM on main DB (this takes a while)...")
        t0 = time.time()
        conn.execute("VACUUM main")
        elapsed = time.time() - t0
        final_size = os.path.getsize(MAIN_DB) // (1024 * 1024)
        log(f"VACUUM done in {elapsed:.1f}s. Main DB: {new_main_size} MB -> {final_size} MB")
    else:
        log("Skipping VACUUM. Run with --vacuum to reclaim disk space (slow, needs 2x free disk).")

    conn.close()
    log("Done. Restart the server to pick up the split.")


if __name__ == "__main__":
    main()
