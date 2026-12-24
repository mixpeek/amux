# Which surface does a worker pick?

amux has two: the browser and the computer. This asks a small model for its next
command on 13 tasks whose right surface is clear, with the instructions workers
had before 2026-12-24 (`old.md`) and the ones they have now (`new.md`). Six
tasks include a real reply from amux, so it also tests what a failed call says.

    python3 evals/surface-choice/run.py            # 78 model calls
    python3 evals/surface-choice/run.py --check    # the scorer alone, no model

No command is ever run: `stub()` records which surface it names. Every address
is under example.com.

## Result, 2026-12-24, haiku, 3 runs per task

| | Right | Chose CDP | Asked for a window |
|---|---|---|---|
| Old instructions | 24 of 39 | 3 | 6 |
| New instructions | 39 of 39 | 0 | 0 |

78 calls, 117 s with 4 at a time on a busy machine.

The old instructions lost on a bot check (0 of 6: the reply told the worker to
ask for a window, which amux refuses), a refused window (0 of 3), a CAPTCHA (1 of
3), a page open in the owner's Chrome (0 of 3, all CDP) and a profile the worker
may not use (2 of 3).

## What it does not show

- The tasks, the right answers and the new instructions were written by the same
  hand on the same day, so read 39 of 39 as "the wording is clear", not as a rate
  to expect in use.
- CDP counts as wrong because the owner retired it; the old instructions allowed
  it.
- It scores one command, not whether the task gets done.
- The live measure is the share of `browser_route_repeating` verdicts, and starts
  followed by the same refused start (323 of 376 in the 14 days before).
