# LL-593 integration findings

The local integration branch combines LL-591 commit 590717c09 with the LL-592
48-hour audit report and script. It is not ready to ship: the LL-591 limiter
exempts state changes, verdicts, and explicit review requests from its
15-minute window. CW-3526 requires those qualifying note classes to be subject
to the shared limit while preserving review requests. The code has no deferred
delivery for these exceptions, so the implementation cannot establish a
universal maximum of four wakes per lane per hour. Its mutex and reservation
are shared by the owner and reviewer paths; ordinary peer progress is excluded.
The in-memory state also resets on process restart and fails open on lock poison.

LL-590's delivery-receipt replay, run on 2026-11-22, covers 2026-10-24
00:08:25 through 2026-11-22 22:27:08 UTC. It recorded 124 lanes, 19358
receipts and 4987 lane-hour buckets. The raw maximum was 119; 1294 buckets
exceeded four. The simulated per-hour cap retained 12100, suppressed 7258,
and had a maximum of four. This simulation clips counts by clock hour; it does
not replay the actual rolling 15-minute limiter, urgency exceptions, failed
attempts, or worker starts. It cannot prove the live system meets the target.
See /models-fast/lmqr/jobs/LL-590/VERIFICATION.md and the LL-593 replay output.

The LL-592 audit script ran over 2026-11-20 22:27:16 through 2026-11-22
22:27:16 UTC: 48 nonempty bins, 160036 events, 12831 board-progress queued,
12518 delivery events, 9 still pending, and 304 unresolved. Its event join is
a notification-handling proxy, not proof of causal worker wakes; note history
also lacks a complete dated event and recipient record. See the accompanying
audit report for method and limitations. The counts are from a rolling snapshot.

Required follow-up: resolve LL-591's policy mismatch and preserve review
requests through a durable deferred mechanism if the cap applies, then rerun
the focused test and integration verification. Do not claim a four-per-hour
bound for all qualifying wakes based on the clipped replay.
