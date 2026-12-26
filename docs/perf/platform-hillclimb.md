# Platform hillclimb

One entry a round (`docs/design/platform-plan.md`, "How each piece is hill climbed"): the change, before, after, the
spread, and whether it was kept. A round that lost is written down too.

## 1. Reading one caller's grants (2026-12-26, step 2, kept)

**Largest cost:** every question about an artifact read and parsed all of its grants. One shared with 10,000 people
read 10,000 to answer for one.

**Change:** read only the grants of those in the request (`Caller::concerned`), by an index on artifact and
principal. A test holds that leaving the others unread never changes the answer.

Five rounds, old and new in turn, on this Mac at load 65 to 90 on 28 cores: the lookup and its JSON, with 10,000
grants on one artifact, timed from Python's sqlite3 in memory.

| | p50, five rounds | p99, five rounds |
|---|---|---|
| Before | 109 to 140 ms | 155 to 246 ms |
| After | 8 to 20 µs | 56 to 201 µs |

The gain is thousands of times the spread. The target, a p99 under 50 µs, is **not shown to be met**: these p99s
are a loaded machine's, and the decision itself is not in them. A quiet machine decides.

**Still open:** a million grants held in memory take 296 MB, against a target of 64 MB. Nothing holds them all in
memory now, so that target may be asking the wrong question. It is measured again once the server's own test runs.

## 2. Streams, the starting line (2026-12-26, step 3)

`api/stream_store.rs`, compiled alone: a million capture-like events of 7 fields in batches of 1,000, on a Mac at
load 150 to 175 on 28 cores. Two of the five rounds finished in the time allowed, so this is a first look and no
comparison.

| | Round 1 | Round 2 |
|---|---|---|
| A million events | 25.9 s | 22.0 s |
| Add 1,000, p50 and p99 | 3.3 and 342 ms | 3.3 and 298 ms |
| Newest 100, p50 and p99 | 0.8 and 24 ms | 0.6 and 340 ms |
| 5,000 events of one host out of 40 | 2.0 s | 1.7 s |
| Bytes an event | 74 | 74 |

The file stayed at its 50 MB limit. **Largest cost:** a filter reads each event as JSON. One read now looks through
100,000 events at most and says when there is more.

## 3. Passing over events a filter does not want (2026-12-26, step 3, kept)

**Change:** events are kept one to a line. A filter looks for its value in the line's text and takes the event apart
only when it is there, then compares the field itself.

Six rounds, old and new in turn, both orders, in memory, 100,000 events, at load 210 to 230 on 28 cores:

| | Before, median (range) | After, median (range) |
|---|---|---|
| 2,500 events of one host out of 40 | 1,047 ms (359 to 1,681) | 30 ms (11 to 684) |
| A host that is not there | 1,115 ms (708 to 2,766) | 91 ms (10 to 548) |
| Add 100,000 | 2,667 ms (1,628 to 4,422) | 3,043 ms (1,654 to 4,591) |
| The first 5,000, no filter | 124 ms (7 to 350) | 16 ms (6 to 303) |

Filtering gains far more than its spread. Adding shows no difference that can be told from the noise: the best of
each is 1,628 and 1,654 ms. Two of the after rounds have a slow outlier, so a quiet machine measures this again.
