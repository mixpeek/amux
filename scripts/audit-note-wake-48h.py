#!/usr/bin/env python3
"""Aggregate the last 48 hours of AMUX note-notification event history."""

import argparse
import json
import sqlite3
import time
from datetime import datetime, timezone
from pathlib import Path


WINDOW_SECONDS = 48 * 60 * 60


def iso_utc(epoch):
    return datetime.fromtimestamp(epoch, timezone.utc).isoformat(timespec="seconds")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--db",
        type=Path,
        default=Path.home() / ".amux" / "amux.db",
        help="AMUX SQLite event database (opened read-only)",
    )
    args = parser.parse_args()
    if not args.db.is_file():
        parser.error("database does not exist: " + str(args.db))

    end = time.time()
    start = end - WINDOW_SECONDS
    conn = sqlite3.connect("file:" + str(args.db.resolve()) + "?mode=ro", uri=True)
    conn.row_factory = sqlite3.Row
    try:
        conn.execute("BEGIN")
        totals = conn.execute(
            "SELECT COUNT(*) AS n, MIN(ts) AS first_ts, MAX(ts) AS last_ts "
            "FROM session_events WHERE ts >= ? AND ts <= ?",
            (start, end),
        ).fetchone()

        hourly = [0] * 48
        cursor = conn.execute(
            "SELECT ts FROM session_events WHERE ts >= ? AND ts <= ?",
            (start, end),
        )
        for row in cursor:
            index = min(47, int((row[0] - start) // 3600))
            hourly[index] += 1

        notice_rows = conn.execute(
            "SELECT q.id, q.idem, "
            "(SELECT json_extract(d.data, '$.mode') FROM session_events d "
            " WHERE d.idem = 'steer-delivered:' || substr(q.idem, 3) "
            "   AND d.type = 'message.delivered' AND d.ts >= q.ts "
            " ORDER BY d.ts LIMIT 1) AS delivery_mode, "
            "EXISTS(SELECT 1 FROM steering_queue s "
            " WHERE s.id = substr(q.idem, 3)) AS pending "
            "FROM session_events q "
            "WHERE q.type = 'message.queued' AND q.ts >= ? AND q.ts <= ? "
            "AND json_extract(q.data, '$.guard') = 'board-progress'",
            (start, end),
        ).fetchall()

        delivered = {}
        pending = 0
        for row in notice_rows:
            if row["delivery_mode"] is not None:
                mode = row["delivery_mode"]
                delivered[mode] = delivered.get(mode, 0) + 1
            elif row["pending"]:
                pending += 1

        queued_count = len(notice_rows)
        delivered_count = sum(delivered.values())
        report = {
            "window_start_utc": iso_utc(start),
            "window_end_utc": iso_utc(end),
            "window_seconds": WINDOW_SECONDS,
            "event_rows": totals["n"],
            "event_hour_bins": 48,
            "empty_event_hour_bins": sum(count == 0 for count in hourly),
            "min_events_per_hour_bin": min(hourly),
            "max_events_per_hour_bin": max(hourly),
            "board_progress_queued": queued_count,
            "board_progress_delivered": delivered_count,
            "delivery_modes": dict(sorted(delivered.items())),
            "board_progress_still_pending_at_snapshot": pending,
            "board_progress_without_delivery_or_pending": queued_count
            - delivered_count
            - pending,
            "database_first_event_utc": iso_utc(totals["first_ts"])
            if totals["first_ts"] is not None
            else None,
            "database_last_event_utc": iso_utc(totals["last_ts"])
            if totals["last_ts"] is not None
            else None,
        }
        print(json.dumps(report, indent=2, sort_keys=True))
    finally:
        conn.close()


if __name__ == "__main__":
    main()
