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
`AMUX_LAND_GATE_CI_RUST=off` turns the whole line off.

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
Signals: `landing` on each Work row and on the session row (the dashboard's
Home list reads "Landing"), and `n_landing` beside `n_considered` in
`GET /api/work`, present when zero.

### D. Not done here

- The resources boundary's refusal text ("Wait and retry") lives in the boundary
  guard, which this lane does not edit. It should name `amux land --detach` as
  the way to land without a local build. Filed as a frustration.
- `finished` with unlanded commits that were never queued (a worker that
  committed and never ran `amux land`) is not detected. The detached-land record
  is the signal used here; a commit-on-main check per terminal needs the
  terminal's checkout, which Work does not record.
