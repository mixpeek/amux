# Fleet efficiency: tokens, then this Mac's resources

Owner, 12:30 PM 12-05: "Finish it up continue iterating until diminishing
returns, then do the same thing for resource utilization on this machine. Make
sure for both (token usage, and resource utilization) we have all the
profiling, monitoring, metrics, hooks, triggers, automations etc. Make sure you
get out of the models way too dont do anything thats on the models path and use
existing amux primitives as much as possible."

This file is the plan and the ledger of what each step measured. It follows
ethos rule 9 ("Does every turn amux starts earn a model turn?") and amux-app's
first pass (e4e56d247, MSG-125155).

## Rules for every step

- **Off the model path.** Nothing here adds a prompt, a tool or a step to what a
  worker does. A lever changes when amux starts a turn, or what a process may
  use; it never changes what the model is asked.
- **Primitives only.** Measurements come from what amux already records (the
  token ledger, `/api/usage/*`, `steering_history`, `host_metrics`,
  `worker_resource_samples`, land.log, the mac-cleanup tick). Watches are
  `kind: "shell"` schedules that exit non-zero only on a regression, so they cost
  no model turn until something is wrong (the scheduler's failure notice is the
  page). Settings are scoped env (global, then group, then worker).
- **One lever at a time.** Measure, land the change with a test and a verdict,
  re-measure 24 h later with the same query, and write both numbers here.
- **Stop at diminishing returns:** when the next lever is worth under 5% of
  daily spend (tokens) or under 1 core of sustained load (resources).

## Tokens

### Baseline, 12-05

Source: `GET /api/usage/attribution?window_hours=24` at 17:4xZ, and
`GET /api/usage/report.md` (7 days) at 20:56Z.

- 7 days: $77,800 at list price across 110,071 API responses, so about
  $11,100 a day. Cache hit 98.4%, so cost scales with context length times
  turns.
- 24 h: $10,914, of which 93.2% started from something other than a person
  typing.

| Source (24 h) | Cost | Turns |
|---|---:|---:|
| a peer lane messaged | $5,590 | 7,417 |
| board-drive nudges | $1,570 | 1,709 |
| schedules (steer:sched) | $1,065 | 1,592 |
| schedules (direct) | $716 | 949 |
| you typed it | $713 | 1,794 |
| goal keeper (steer:goal) | $509 | 444 |
| scoped-context | $159 | 239 |
| signal-subscription | $155 | 167 |

Largest single pairs: mixpeek-meta-worker to mvs-infra $1,953 (2,652 turns);
board-drive into mixpeek-frustrations $1,570 (1,709 turns); goal keeper into
backend $510 (445 turns).

### What the baseline cannot tell yet

The attribution table charges every turn after a delivery to that delivery, so
a delivery that started an hour of real work and one that started a single
"nothing new" turn look alike per turn. amux-app found this on 12-03: most of
board-drive's and the meta-worker's turns were real work. The missing measure
is, per producer: **deliveries after which the lane did no work** (no edit,
write, commit, land, push, send or API write before its next delivery: the
`did_work` predicate the goal keeper already uses).

### Levers, in order

1. **Measure waste per producer (this step).** Add "deliveries followed by no
   work" and their cost to `/api/usage/report.md`'s "Deliveries by producer"
   table, from `steering_history` and the transcripts, with the `did_work`
   predicate. Watch: a shell schedule that exits non-zero when that cost rises
   more than 20% over its 7-day median.
2. **The producer with the most no-work cost**, chosen from 1's table. The
   likely candidates and the change each would get:
   - goal keeper: already sends nothing after three identical no-work turn
     endings (e4e56d247); next would be backing off on the lane's own state
     (a needsyou card it waits on) instead of turn text.
   - board-drive: skip a nudge when the lane's cards have not changed since
     the last nudge that produced no work.
   - schedules: a schedule whose last N fires produced no work gets a backoff
     and a notice to its owner, never a silent stop.
   - peer messages: a message with no ask (the 82% the global CLAUDE.md
     measured) is held for the receiver's next boundary instead of starting a
     turn.
3. Re-measure, record here, repeat until a lever is under 5% of daily spend.

## This Mac's resources

### Baseline, 12-05

- 28 cores, 96 GB. 15-minute load 40 to 84 through the working day (RCAs
  20261205-031414, -092136, -124630; host_metrics has a sample every ~5 min).
- What holds it up, from today's RCAs:
  - Land gates and prechecks: 4 to 5 cores, two gate slots plus detached
    prechecks.
  - mixpeek's per-run precheck trees (lane check, sparse clone,
    node_modules, render extract): fseventsd at 100-117% and 2.4 to 5.6 GB
    (RCA 20261205-113606; mixpeek-cicd's 11d93de615d, 13b20521c9a and
    a79f00ea970 keep those trees).
  - Rosetta launch checking (Intel Homebrew under /usr/local): about 1.5 to
    1.9 cores in ecosystemd, ecosystemanalyticsd and oahd. The owner's call.
  - Lane jobs in working hours (mxp-decomp, mxp-brand-a-day); each moved
    itself to off-hours after a message, which every new lane must relearn.
- The worker view's peek route ran p95 813 ms and up to 208 s under that load
  (f1eb65deb stops it reading as "server unreachable").

### Levers, in order

1. **Owner present or away.** Your Mac's idle time (no keyboard or mouse for N
   minutes) with a clock window fallback (default 09:00-18:00 ET), as scoped
   env. While you are present, worker builds, tests and jobs run at background
   QoS (`taskpolicy -b`) and the boundary guard's thresholds are lower; while
   you are away the work queued for later runs. "Wait for tonight" becomes one
   scheduler call, so lanes stop inventing their own start/stop schedules.
   Verdict on every mode flip. (Owner asked about this at 1:04 PM 12-05.)
2. Land gates: fewer full test runs per land (the land-gate load above).
3. Re-measure from host_metrics with the same query, record here, repeat until
   a lever is under 1 core.

## Ledger

| Date | Lever | Before | After (24 h later) |
|---|---|---|---|
| 12-03 | goal keeper stall check (e4e56d247, amux-app) | steer:goal ~$1,230/day | $509/day (12-05) |
