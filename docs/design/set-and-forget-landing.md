# Set-and-forget landing

Parent: `VISION.md` (A4, A5, A6, A9). Owner: amux-frustrations.

Owner, 2026-12-23 14:32 and 14:53: workers in Home Work should finish, land
and close out without anyone checking whether their work is committed or
pushed. "The goal is set and forget."

## What was waiting, measured 2026-12-23 14:35 to 15:00

- `GET /api/work`: 21 Home Work items, 11 reading `working`. Peeked, none of the
  11 was working. Four ran hand-written `while load high; sleep 20` loops before
  building or testing, because the resources boundary refuses heavy commands at
  `critical` and tells them to "wait and retry". Three held a background
  `amux land` that was at place 27 of 27 for 2 land-gate slots. The rest ran
  local builds or e2e under `AMUX_RESOURCES_ACK`.
- Host: load 110 to 186 on 28 cores all day, about 60 workers.
- `~/.amux/logs/land-gate.log`, last 24 h: 52 gates finished, 23 passed and 29
  failed. Median 17 min, p90 2.7 h, max 4.6 h, 50.9 gate-hours in total. One
  gate's local server prebuild took 7904 s. Blockers: push hooks 10, review 5,
  e2e 4, Rust 3, mixes for the rest.

So three separate things kept a worker "working":

1. The worker believed it had to build and test locally before landing, and
   waited for load to do it.
2. The land gate, at critical load, still compiled amux-server locally for the
   e2e leg of any server change, and every such gate stood in the one 2-slot
   line, even after 39aba0e93 sent the Rust leg to CI at critical load.
3. A worker that ran `amux land` (not `--detach`) stayed mid-turn for hours,
   and a Work item with a live background task reads `working`, so it was never
   idle and never retired.

## What exists already

- `amux land --detach` queues and returns. A detached wrapper runs the land in
  its own session, re-runs it up to twice when a holder requeues its ticket,
  writes a clean land as a receipt (no wake) and wakes the lane on a failure.
- `scripts/land_gate.py` hands the Rust leg to CI (`rust.yml` on a pushed
  `land-ci/<id>` ref, the `test` job decides) when the host is critical
  (39aba0e93).
- `crates/amux-server/src/api/land_queue.rs`: a server-owned queue (contract
  rule 5) for repositories that declare `amux.queueGate`. amux does not declare
  one, so amux lands take the client path above.
- Work items retire (archive, processes ended, conversation kept) once idle at a
  prompt for `AMUX_WORK_IDLE_MINUTES` (10), and the owner's next send wakes one.

## Design

Make the cheap path the honest one at each of the three points, using what is
there, with no new primitive.

### A. At critical load a land gate compiles nothing locally (the CI line)

`scripts/land_gate_weight.py` answers `ci` instead of `build` when the host is
critical and the CI handoff is on (`AMUX_LAND_GATE_CI_RUST` auto or always). In
`amux land`, a `ci` gate waits in its own line, `AMUX_LAND_GATE_CI_SLOTS`
(default 6), since its compiles run on GitHub; it never holds one of the two
compile slots. In the gate:

- the Rust leg goes to CI (reason `ci_line`) even if load has dropped since it
  was queued, since it was queued on the promise that it compiles nothing;
- the e2e leg of a change that would build the server is decided by the same CI
  run's `e2e` job, so the gate waits for `test` and `e2e` of one run;
- the 300 s wait for load is skipped: nothing heavy runs here.

A red or missing CI job still blocks (`rust_unmeasured`, `e2e_unmeasured`), so
no bar is lowered. Cost: the dispatched run's e2e shards now finish instead of
being cancelled after `test`, on GitHub's runners rather than this Mac.
`AMUX_LAND_GATE_CI_RUST=off` turns the whole line off. `always` (owner,
2026-12-24) sends every land that would compile there at any load, a gate started
by hand with `scripts/land_gate.py` included (`verdict=land_gate_joined_ci_line`).
It is the default where the repository has `land.yml` and the machine holds the
App key; `auto` anywhere else. Set another value in the Scope tab at global
level: each gate reads that file, so no worker restarts. An `[owner]` change
reads as `auto`, since the pool refuses it. A
land that compiles nothing (a test, a doc, a script) stays in the light line
here, which takes under a minute and would otherwise wait for the one runner.

Log signals: `verdict=land_gate_ci_line` (CLI), `verdict=land_gate_weight_ci`
(weight), `verdict=e2e_leg_ci_offload result=...` and the existing
`verdict=rust_leg_ci_offload reason=ci_line`.

Rejected: making the server queue (`land_queue.rs`) the amux path now. It is the
right end state (one owner, bounded concurrency) but switching amux to
`queueGate` moves every lane at once onto a path amux itself has not been run
on, on the most loaded day measured. The CI line removes the local compile, the
thing that made the queue 27 deep, inside the path every lane already uses.

### B. The worker is told to end its turn

`amux land --detach` ends with: "Nothing to watch: end your turn. The harness
lands it and wakes you only if it is refused." The wrapper's intermediate
requeue notices (the land runs again by itself) become receipts, so a worker is
woken once, by the final refusal, with the finding (ethos rule 9).
Log signal: `verdict=land_requeue_receipt_held`.

`CLAUDE.md` (Landing a change) says the same thing to every worker: commit,
`amux land --detach`, end the turn; do not wait for load and do not build
locally to land, since the gate decides on CI when the host is critical.

### C. A Home Work item says `landing` until its land is done

`GET /api/work` reads a terminal's live detached lands
(`~/.amux/locks/detached/<pid>`, line 1 its name, the pid alive). With one in
flight the row reads `landing` and carries `landing: <n>`, even after the
terminal has retired. With none, an archived terminal reads `finished` as
before. A refused land wakes the terminal (the wrapper's `amux send`, which
`send_post` delivers to an archived Work terminal). So the owner reads
`finished` only when nothing of the terminal's is still on its way to main.
The row also carries `landing_step`, where the land is on its way: `checking`
(no ticket yet), `in_line` with its `place`, or `merging` (it holds the lease
or rides in the holder's batch), read from `~/.amux/land-pending` and the queue
dir. Home shows it as a three-step mark with words in place of "Landing"
(owner, 2026-12-25).
Signals: `landing` on each Work row and on the session row (the dashboard's
Home list reads its step), and `n_landing` beside `n_considered` in
`GET /api/work`, present when zero.

### D. Not done here

- The resources boundary's refusal text ("Wait and retry") lives in the boundary
  guard, which this lane does not edit. It should name `amux land --detach` as
  the way to land without a local build. Filed as a frustration.
- Closed 2026-12-26: `finished` with unlanded commits that were never queued.
  `runtime_jobs/release_keeper.rs` asks git which commits at the tip of any
  checkout carry a worker's `Amux-Session` and are not on main, so no terminal
  has to record its checkout. `amux unreleased` and Pipelines read the result.
  The unit is the checkout, not the worker: on 2026-12-26 194 checkouts of 52 workers held such
  work, and one live land by a worker with 21 of them hid the other 20. Asking whether the same
  file contents are on main, by merge or by blob, took 30 s a tip and 236 s a repository on the
  loaded Mac, so squashed work is recognised by its requests, or dropped by its worker
  (`amux unreleased drop`).

## Stage 2: the land hand-off service (owner, 15:42, items 2 to 4)

Items 2 to 4 of the owner's 15:42 message (a merge service that batches,
tests and bisects; fast land with revert-on-red and flaky quarantine; wake on
events) mostly exist already, behind a switch amux has never thrown:

- `crates/amux-server/src/api/land_queue.rs` is the merge service. One owner
  (the server), bounded concurrency, composes queued commits on origin/main,
  gates the batch as one tree, bisects a red batch so one lane's change never
  refuses another's, returns only the culprit to its lane, and messages the
  lane on the outcome. It turns on for a repository that declares
  `amux.queueGate` in `.amux/land.conf`.
- `crates/amux-server/src/api/land_red.rs` is revert-on-red (SA-9). It
  watches every push the queue made against `amux.queueChecks`, re-runs a red
  run's failed jobs once (a pass is `land_red_flaky`), and on a second red
  with a green base queues a revert at priority (`amux.queueOnRed = revert`),
  capped at 2 a day, never reverting a revert.
- amux has no `.amux/land.conf`, so every amux land takes the client path.

So the next stage is to declare those keys for amux, with the gate command
being the hand-off below, and the executor pluggable. It is not flipped in
this change: it moves every lane's land path at once and must first be run on
one change that lands and one that is refused (the same proof the pool's
`land.yml` needs).

### What a worker submits

`amux land --detach`, unchanged. The CLI posts `POST /api/land`:

| field | meaning |
|---|---|
| `repo` | the checkout's common git dir (the queue key) |
| `sha` | the tip; the range is `merge-base(origin/main, sha)..sha` |
| `lane` | the worker (`X-Amux-Session`), who is woken on a refusal |
| `card` | optional board card the land closes or annotates |
| `tree` | the checkout it came from |

The worker then ends its turn. Nothing else is asked of it.

### What the service does per batch

1. Compose the batch on origin/main in its own worktree (exists).
2. Review on the Mac (`land_review.py`, model calls, needs the Claude login).
   A red review refuses the entry before anything is dispatched.
3. Executor, chosen by `AMUX_LAND_EXECUTOR` (`local` today, `ci`, `pool`):
   `local` runs `land_gate.py --no-review` here; `ci` and `pool` push
   `refs/heads/land-ci/<id>` at `head` and dispatch `land.yml` with `id, base,
   head`, then read `land-verdict.json` (`verdict` land_pass, land_fail or
   land_unmeasured). The executor answers and never pushes. On `land_pass`
   the service fast-forwards main to `head` if main is still `base`; if main
   moved it recomposes and runs again (staleness is the service's to detect).
   Until the pool has passed a real check, `pool` falls back to `ci` (hosted
   runners) or `local`.
4. Red batch: bisect with `push=false` probes on prefixes (exists for the
   local executor).
5. After the push: land_red watches `amux.queueChecks`; red twice on a green
   base is a revert at priority (exists).

### What the service reports back, per entry

`{entry_id, lane, sha, verdict: merged|refused|reverted|unmeasured,
landed_sha, revert_sha, run_url, failing[], flaky[], card}`, written to the
`land_queue` row (exists, minus `flaky` and `revert_sha`, which land_red
records on its episode) and delivered as one wake:

- `merged`: a receipt on the lane, no wake (as the detached wrapper does).
- `refused` or `reverted`: one message to the lane with the failing tests and
  the run url, and a `desc_append` on `card` when one was given.
- `unmeasured`: resubmitted by the service, at most twice, then refused as
  unmeasured; never a pass.

### Flaky quarantine

A test named in `flaky` (failed, then passed on rerun) or failing on main too
is quarantined: the service files one card per test on the owning board
(`land_flaky: <test>`), and the gate's existing "passes on rerun or fails on
main: named, does not block" rule (CLAUDE.md, Gate before main) keeps it from
refusing a land. Not built yet.

### Wake on events

The verdict's arrival is the event. The runner has no network path or
credential to this server, so the server makes one poll for all outstanding
runs together: `GET actions/workflows/land.yml/runs?event=workflow_dispatch`
every 30 s, only while at least one run is outstanding, matching run names
`land <id>`, then downloads each finished run's `land-verdict` artifact. That
replaces the one poll loop per gate that 39aba0e93 runs today. The worker
never polls: the service wakes it once (or appends to its parked card).

Post-land check (revert-on-red): `base` is the last good main sha, `head` the
landed sha; `base == head` is refused as land_unmeasured. land_fail there is a
revert at priority through land_red's caps.

### Where the pool contract does not fit (for amux-cloud)

Settled by the 2026-12-23 revision (the pool never pushes, the service
detects staleness, one server-side poll): two writers on main, the missing
review field, and the wake path. Still open:

1. `flaky` needs a shape for quarantine: `[{test, file, first: fail, rerun:
   pass, also_red_on_main: bool}]`.
2. `land_unmeasured` from a spot preemption needs a resubmit cap on one side;
   proposal: the service retries twice, then refuses as unmeasured.
3. `[owner]`-tier changes stay on the local gate, so one batch can need two
   executors. Proposal: the service splits an owner-tier entry into its own
   batch.

## Stage 2 status (2026-12-23 evening)

### Built

- **One poller for CI waits** (`scripts/land_gate.py`, `ci_state`,
  `ci_poll_all`). Gates register `land-ci/<id>` under `~/.amux/land-ci/out`.
  Per 30 s interval one gate (whoever creates that interval's tick file) lists
  the workflow's dispatched runs once for every registered ref and writes each
  ref's run and jobs to `~/.amux/land-ci/state`. A gate with stale or missing
  state polls itself, so a dead poller strands nobody. A run's deadline counts
  from its start; time queued on GitHub has its own bound
  (`AMUX_LAND_GATE_CI_QUEUE_MAX_S`, 6 h). Log: `verdict=land_ci_poll`. The same
  poller is where the pool's `land.yml` runs plug in (match `land <id>`, read
  the `land-verdict` artifact instead of jobs).
- **Flaky quarantine** (`quarantine_update`). The list is a host file,
  `~/.amux/land-gate/quarantine.json`, beside the gate receipts: it is machine
  state about test behaviour, so it should not cost a commit to change. A test a
  leg names as `flaky` or `inherited`, or that a pool verdict lists, is added
  with one board card. It never blocked a land and still does not. Nothing is
  skipped, so the suite keeps running and reporting it. It leaves after
  `AMUX_LAND_GATE_QUARANTINE_CLEAN_N` (5) gates in a row ran its leg and did not
  name it. Log: `verdict=land_quarantine_added` / `_released`.
- **Pre-commit on a critical host** skips its workspace lint run for a Rust
  commit and logs `verdict=precommit_rust_deferred_critical`.

### queueGate for amux: not enabled, and why

The owner's authority covered turning on `land_queue` batching and bisect plus
`land_red` revert-on-red for amux, on condition of showing it end to end on a
temp repo first. That condition was not met, and enabling it today would make
landing slower. What breaks:

1. `amux land` runs the full local land gate before it posts to the server
   queue (the gate block precedes the contract-rule-5 block in `cmd_land`). With
   `queueGate` declared every land is gated twice: locally, then by the queue.
2. The queue's own gate leg (`land_queue.rs`, `land_gate_leg`) runs
   `land_gate.py --pre-push` per span, which requires each commit's local
   receipt. So the local gate cannot simply be dropped from the client path
   without changing that leg to accept the queue's own verdict.
3. `land_red` judges pushes by `amux.queueChecks` workflow runs on GitHub. A
   temp local repo has none, so revert-on-red cannot be shown end to end there.
   Its Rust tests (`a_confirmed_red_reverts_the_one_land_through_the_queue_exactly_once`,
   `a_red_that_passes_its_rerun_is_flaky_and_reverts_nothing`, and the bisect
   test `a_red_batch_is_bisected_so_only_the_red_commit_is_refused`) cover it
   on temp repos with a stub, but no Rust build could start on this host in 30
   minutes today, so they were not run.

To make it work: with `queueGate` declared, `cmd_land` posts first and lets the
queue run the gate (the pool or the CI line as executor); `land_gate_leg`
accepts the gate verdict it just computed instead of a client receipt; and
`amux.queueChecks = gate` with `amux.queueOnRed = revert`. Turning it off again
is deleting `.amux/land.conf`, or `AMUX_LAND_QUEUE_DECLARED=0` in server.env.

## Stage 3 (2026-12-23 night)

### A. The CI line goes to the runner pool

A gate in the CI line (`AMUX_LAND_GATE_WEIGHT=ci`) whose repository has
`.github/workflows/land.yml` on main sends one pool check in place of its rust,
e2e, checks and push-hook legs (`pool_leg` in `scripts/land_gate.py`). The
review leg still runs here. The check pushes `refs/heads/land-ci/<id>`,
dispatches `land.yml` with `id`, `base` (origin/main) and `head` (the composed
commit), and the shared poller lists `land.yml` runs, matches the one named
`land <id>`, and downloads its `land-verdict` artifact when it completes.

- `land_pass` maps to `pool_pass`. `land_fail` maps to `pool_fail`, which
  blocks and carries the verdict's `failing` list. `land_unmeasured` never
  counts as a pass: it is resubmitted at most `AMUX_LAND_GATE_POOL_RESUBMITS`
  (2) times, then reads `pool_unmeasured`, which blocks. A refusal with
  `blocked_by: ["owner"]` is not resubmitted.
- The verdict's `flaky` and `inherited` lists feed the quarantine list.
- Owner-tier changes never go to the pool (it refuses them); they keep the
  local legs. Log: `verdict=land_pool_skipped why=owner_tier`.
- Fallback to the rust.yml legs: no `land.yml` on main, a push or dispatch
  refused, or a check still queued past `AMUX_LAND_GATE_CI_QUEUE_MAX_S` (6 h).
  `AMUX_LAND_GATE_POOL=off` turns the pool off.
- Batching. The pool is one box running one check at a time, so gates file a
  request under `~/.amux/land-ci/pool/req` and whichever gate holds the queue
  lock leads a round. It stacks every waiting request on the same base into one
  chain with `git merge-tree` (base, base+A, base+A+B, ...), checks the tip
  once, and on red bisects the chain's prefixes with further checks. Requests
  before the first red prefix pass, the one that turns it red fails, and the
  rest wait for the next round. A request that does not merge onto the stack
  waits for its own round. A request whose gate has ended is dropped. Log:
  `verdict=land_pool_round batch= left_out= decided= probes=` and one
  `verdict=land_pool_check` per check.

### B. A stale base never goes back to the worker

The refusals measured today ("the change does not apply to origin/main") came
from the gate's compose step, which cherry-picked the whole `base..head` range.
A commit already on main under another sha (landed by a batch, or an earlier
land of the same work) then conflicted with later changes to the same lines.
`amux land`'s own `git rebase` drops such a commit and replays the rest
cleanly. Compose now replays the way a rebase does: commits whose patch is
already upstream are dropped (`verdict=land_gate_compose_dropped_upstream`),
and only a real conflict refuses, naming its files
(`verdict=land_gate_compose_conflict`). A lost push race was already handled:
the push loop refetches, re-composes onto the new main and retries, and a land
that runs out of tries is requeued (at most `AMUX_LAND_REQUEUE_MAX`, 2) with a
receipt instead of a message. The worker hears back on a real conflict or a red
check.

### C. `amux wait resources`

`amux wait resources [--below critical|strained] [--hours N]` registers two
amux schedules for the calling worker and returns at once, telling it to end
its turn:

1. A prompt schedule every 2 minutes whose `when` check
   (`amux wait resources --check`) passes only once the pressure level is below
   the threshold. `when_once` disables it after that one wake, and `until` ends
   it at the lifetime (12 h). A check that fails costs nothing.
2. A `once` schedule at the end of the lifetime, allowed through a critical
   host, that wakes the worker saying the machine is still high, only if the
   first never fired.

A second ask while one is open reuses it. A machine already below the threshold
registers nothing. Each registration, wake and expiry writes one line to
`~/.amux/logs/wait-resources.log` (`verdict=wait_resources_registered`,
`_wake`, `_expired`). `amux resources` and the cargo wrapper name the verb when
the machine is critical. The boundary guard's refusal text belongs to its
owner, and a frustrations entry asks for it to name the verb too.

### D. The owner's Home chats

Their 38 commits are in amux-cloud's `chats-all1` check on the owner's
instruction. This work does not land them.
