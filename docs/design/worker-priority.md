# Worker priority

Owner, 2026-12-25: "Give me the ability to prioritize workers, that way anything that
worker does (code, cicd, permissions, etc.) is elevated", and "demote workers / reduce
their compute. They don't stop they just reduce resources they can access."

Each worker is High, Normal, Low or Background. The value is `AMUX_WORKER_PRIORITY`,
set for a worker, a group or everyone (worker wins, then group, then global).
`AMUX_WORKER_PRIORITY_UNTIL` beside it is the epoch second it ends; after that the worker
follows its group or the global setting again.

## Where to set it

- **Metrics > Workers:** every running worker's row has its priority and where it comes
  from. High workers are listed first.
- **The worker's ⋯ menu:** Priority.
- **The worker's Configurations > Resources:** Priority.

All three use one list, one dialog and one setter in `app.js`. The end time is "Until I
change it", 2 hours, or the next 8 AM on the device you set it from.

## What it decides

| Where work waits | High | Low and Background | The bound |
|---|---|---|---|
| CPU (`tool_host.rs`) | nice 0 | nice 10 with utility QoS; nice 15 on the efficiency cores | they always run, slower |
| The build line (`safe-cargo.sh`) | goes next, ahead of land gates | yield to anyone better who is waiting | each build yields 30 min at most |
| The land gate line (`amux land`) | ahead of every gate that came in the last 6 h | gates that come up to 1 h (Low) or 2 h (Background) later may pass | once a gate has waited longer than that gap, nothing passes it |
| The line for main (`amux land`, any repository) | as if it came 6 h earlier; an approved `--priority` gate fix still goes first | as if it came 1 h (Low) or 2 h (Background) later | after a real wait of 4 h any ticket moves up |
| Model turns (`runtime_jobs/turn_pace.rs`) | never slowed | a wait after each tool call: 10 s (Low), 30 s (Background), never over 60 s. Automated messages and other workers' messages arrive together, every 5 min or every 15 min, never longer | Low and Normal only while a starred worker works; the owner's messages never wait |
| The runner pool's next round (`land_gate.py`) | leads the round | the same rule | the same rule |

Every reorder says who passed whom and why: `verdict=cargo_yields_to_priority`,
`cargo_priority_turn`, `cargo_priority_yield_over`, `land_gate_priority_ahead`,
`land_gate_priority_yields`, `land_pool_priority`.

- The deploy build has a turn of its own and is not affected.
- A Low worker's land gate builds as Normal. It already holds one of the machine's few
  gate slots, and slowing it there would hold up the gates behind it.
- Not reordered: the precheck line.
- `AMUX_CARGO_PRIORITY=0` on a build, or `AMUX_LAND_GATE_PRIORITY=0` on a land, opts that
  one out.

The server reads the setting in `tool_host::priority_setting`. The scripts read it in
`scripts/worker_priority.py`. Both are tested against `scripts/worker-priority-cases.json`.

## Starred workers and the rest

Owner, 2026-12-25: prioritize some workers, and the others give way by themselves, without
each new worker taking a slice from the starred ones. So there are two pools. Starred workers
(`high`) are guaranteed `AMUX_STAR_SHARE` percent (60); everyone else, however many, divides
the rest, and has all of it while no starred worker is working
(`runtime_jobs/star_share.rs`).

| Resource | What the share does |
|---|---|
| Tokens | The whole is what is left of the accounts' weekly allowance. Others slow further as it nears what the starred workers need until the accounts reset, at most the share |
| CPU | macOS has no percentage. While a starred worker waits for a core, others' commands run on the slow cores, and go back 10 minutes after it last waited. Builds, land gates and pushes stay, since others queue behind them |
| Memory | Not split. Slowing a worker gives none back, and nothing is stopped for it |
| Disk | Speed follows the slow cores. Space keeps its limit per worker: a full disk stops the starred ones too |

Set in Metrics > Workers: the star on a row, the share above the table, and a row opens to that
worker's settings. "Reset all" clears `RESET_KEYS` at every scope through `PUT /api/scope`, so each
write is checked and in the ledger. `AMUX_STAR_SHARE=0` turns the split off; `AMUX_STAR_CORES=0`
turns off the core half. Log: `star_share_tokens`, `star_share_cores_given`,
`star_share_cores_returned`.

## Turns

Tokens are spent per step: every tool call sends the whole context again. So there are two
savings. Held messages arrive in one turn instead of one turn each, which spends less. The
wait after each step only spreads the same work over more time.

- Not held: the owner's messages and answers, a High worker's messages, a resume after a usage
  limit, a compaction. The list of what can wait is `HELD_GUARDS`.
- For 10 minutes after the owner writes to a worker, its steps are not slowed.
- The step wait is a Claude hook (`scripts/hooks/turn-pace.sh`). Codex and Gemini workers get
  the message half only. An isolated worker is slowed in neither way (A9).
- `AMUX_TURN_PACE=0` turns it off, `AMUX_TURN_PACE_STEP_S` and `AMUX_TURN_PACE_EVERY_S` change the
  numbers, each for a worker, a group or everyone.
- Log: `turn_pace_never_waited` (WARN, a worker marked slowed whose hook does not wait), `turn_pace_changed`, `turn_pace_released`, `land_line_priority`.
- It does not reserve usage: the account's limit is still shared by every worker on it.

## When it does not reach a worker

The CPU half works only when the worker's commands run in its own tool host. A worker
that started before 2026-12-24 runs them directly, beside everyone else's.
One worker was set to High that way on 12-25 and got 2.1 of the 18.2 cores it
wanted.

`GET /api/metrics/workers/live` and `/workers/priority?worker=` answer
`priority_in_force`: true, false, or null when no command of the worker has been seen. It is
read from the process tree every 30 s. The row and Configurations say it in words when it is
false and the worker is not Normal, and the log says it once for a High worker
(`verdict=worker_priority_not_in_force`). amux never restarts the worker for this.

`safe-cargo.sh`, `amux land` and the pre-push hook move themselves into the host, so an old
worker's builds and lands get its priority without a restart. Its other commands do not.
The build and land lines above do not depend on the host.

## Refusals a High worker still meets

Priority changes order. It allows nothing new. These are the owner's to decide.

| Refusal | What it does tonight | Could priority relax it? | What it needs from the owner |
|---|---|---|---|
| Load limit (`boundaries.toml`, `resources`) | At 2.5 load per core every heavy command is refused, for every worker | Yes, the most useful one. A High worker could be let through one heavy command at a time, since the build line already bounds what runs | A yes to a higher limit for High (for example 4.0), and approval of the change to `boundaries.toml` and `boundary-guard.py`, both `[owner]` files |
| Disk budget (same file) | 100 GB of scratch per worker | No. A full disk stops everyone. Raise the one worker's `AMUX_WORKER_DISK_GB` | Nothing new: the setting exists |
| Subagent cap (`subagents`) | A new subagent is refused at the cap, or when the account is nearly out of usage | The cap, partly: a higher `AMUX_MAX_SUBAGENTS` for that worker does it today. The usage floor should stay, since all workers share the account | A number for High, if it should follow priority by itself |
| Land review tiers (`scripts/review-tiers.txt`) | `[deep]` changes get a longer review and need a `Revert:` line | No. The tier follows the change, whoever makes it | None suggested |
| Owner approvals (`[owner]` files, money, outside sends) | Held until the owner answers | The answer, no. The order of what waits, yes: a High worker's requests could be listed first in Needs you | A yes to sorting Needs you by priority |

Memory pressure also refuses new worker starts, and automated dispatch is held while the
machine is critical. Neither reads priority.

A worker cannot raise itself through the settings API: the key is absent from the list of
settings a worker may write in its own scope (`WORKER_ENV_KEYS`, `api/scope.rs`).

## Does this belong in rmux?

rmux is real and has not landed. It is `crates/rmux` in commit `3eca1c337` ("workers run in
rmux, amux's own terminals, in place of tmux"), written by the `hillclimb-spin-mfa2` worker on
2026-12-24. As of this writing nothing named rmux is on main, where workers still run in tmux
(or herdr).

rmux gives each worker's terminal a macOS job of its own, so a worker's CPU share stops
depending on the tool host. That is the half of this feature it touches. Priority itself
belongs where it is now, for three reasons:

- It is a scoped setting, and the server owns those.
- Two of its three effects are lines for builds and lands, which no terminal sees.
- It has to work for workers in tmux, herdr and rmux alike.

When rmux lands, two things should be checked: whether its terminal process should start at
the worker's priority, and whether `priority_in_force` should then also count a command run
directly in an rmux terminal as reached.
