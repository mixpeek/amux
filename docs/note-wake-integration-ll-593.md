# LL-593 integration findings

The integration combines LL-591 commit `590717c09` with the LL-592 48-hour
audit report and script. Owner and reviewer paths share the same per-lane
reservation. Ordinary peer progress stays on the card. The reservation bounds
non-urgent human and coordinator note enqueues to four per lane per hour while
the same server process retains the limiter state and its mutex is healthy.

CW-3526's cap on all qualifying notes remains unmet. State changes, verdicts,
and explicit review requests bypass the 15-minute window. Requests enter the
steering queue without waiting for a limiter slot. Tests cover that behavior,
so those paths can exceed four enqueues per lane per hour. The limiter state
resets on process restart and fails open if its mutex is poisoned.

LL-590's delivery-receipt replay, run on 2026-11-22, covers 2026-10-24
00:08:25 through 2026-11-22 22:27:08 UTC. It recorded 124 lanes, 19358
receipts and 4987 lane-hour buckets. The raw maximum was 119; 1294 buckets
exceeded four. The simulated per-hour cap retained 12100, suppressed 7258,
and had a maximum of four. This simulation clips counts by clock hour; it does
not replay the actual rolling 15-minute limiter, urgency exceptions, failed
attempts, or worker starts. It cannot prove the live system meets the target.
The replay uses the LL-590 method from `LL-590-5009.md` in the coordinator card
archive. It selects successful `steering_history` rows whose text starts with
`[board note on `, groups by session and UTC hour of `delivered_at`, and
retains at most four receipts in each group. It covers owner-note receipts.
Reviewer prompts use a different prefix, and the receipt history omits note
writes without a recorded send.

The LL-592 audit script ran over 2026-11-20 22:27:16 through 2026-11-22
22:27:16 UTC: 48 nonempty bins, 160036 events, 12831 board-progress queued,
12518 delivery events, 9 still pending, and 304 unresolved. Its event join is
a notification-handling proxy, not proof of causal worker wakes; note history
also lacks a complete dated event and recipient record. See the accompanying
audit report for method and limitations. The counts are from a rolling snapshot.

The integration repeated both read-only checks on December 8 UTC. The replay
covered November 8 07:02:43 through December 8 06:34:02 UTC. Across 153 lanes
and 4,702 lane-hour buckets it counted 17,411 receipts. The raw maximum was
119, and 1,094 buckets exceeded four. Clipping each bucket to four retained
11,006 receipts and suppressed 6,405. The fresh 48-hour audit ended at
06:47:12 UTC with all 48 bins populated. It counted 1,252 queued notices,
1,126 recorded deliveries, 3 pending notices, and 123 unresolved outcomes.
