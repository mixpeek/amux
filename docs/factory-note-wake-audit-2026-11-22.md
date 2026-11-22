# Factory note wake audit (48 hours)

## Method

Run from the repository root:

```sh
python3 scripts/audit-note-wake-48h.py
```

The script opens `~/.amux/amux.db` read-only, takes a SQLite read snapshot, and
reports aggregates only. To use another event database, pass `--db PATH`. The
window is the 172800 seconds preceding the script's captured end time. Hourly
bins divide that exact window into 48 intervals; they are not wall-clock hours.

## Measured result

Audit run: 2026-11-22 15:57:19 UTC. Window: 2026-11-20 15:57:19 through
2026-11-22 15:57:19 UTC.

- Event history: 154865 rows, with at least 719 and at most 5709 rows in each
  of the 48 hourly bins; no bin was empty.
- Board-progress notifications: 11974 `message.queued` events.
- Matching `message.delivered` events: 11663 (97.4% of queued events). Modes:
  8272 `at-boundary`, 1784 `batched`, 1607 `overdue-mid-turn`.
- At the audit snapshot, 30 of the queued notifications without a matching
  delivery event remained in `steering_queue`.
- The other 281 queued notifications had neither a matching delivery event nor
  a matching current queue row at the snapshot. This is an unresolved event
  outcome, not evidence of a lost wake.

The figures are event-history measurements for the query window. Re-running
the command produces a new rolling window and snapshot, so counts will change.

## What this measures, and what it does not

`api/board.rs` queues a board-progress notice for a running owner and reports
that the owner will see it at the next turn boundary (`progress_notify` around
lines 13471-13551). The same route also has a separate reviewer notification
path. `api/session_verbs.rs` writes durable `message.queued` events and emits
`message.delivered` events with a delivery mode (`steer_enqueue` around line
6321; delivery around lines 14734-14743). The audit joins those events by
notification ID and also checks whether the queued ID is still in
`steering_queue`.

These events measure queued board-progress notifications and their recorded
delivery handling. They are a proxy for note wake behavior. They do not
establish that a worker started a new turn because of a particular note, read
the note, or acted on it. The queue event stream does not provide a complete
denominator of all note writes and failed notification attempts, and the
`board-progress` guard aggregates owner and reviewer notices. The 281
unresolved outcomes cannot be classified from the queue/delivery/current-queue
join alone. Thus the available history spans 48 hours, but an end-to-end
48-hour causal wake rate cannot be measured from it.
