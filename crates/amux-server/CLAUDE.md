<!-- rules: parent=../../CLAUDE.md owner=amux-vision enforces=A4,A5,A9,A11 -->
# amux-server

The axum server: `src/api/` (one module per API family), `src/db/` (SQLite), `migrations/`
(SQL, append-only), `src/runtime_jobs/`, `src/backend/` (tmux and herdr). Integration tests in
`tests/`.

## Building and testing

- `CARGO_TARGET_DIR=~/.amux/rust-build-target`: one shared build dir, never per session.
- Local cargo goes through `scripts/safe-cargo.sh` (memory and disk budgets).
  `cargo check --workspace` for syntax; before push,
  `cargo clippy --workspace --all-targets -- -D warnings`.
- Tests: `scripts/test-contended.sh -p amux-server` (same arguments and exit status as
  `cargo test`). The builder may swap the shared binary while tests spawn it, so a red suite in
  a module you did not touch can be that; the wrapper says which kind of run it was.
- A new repo-walking test is listed in `scripts/ci-affected.mjs`.

## Diagnostics (A5)

Every diagnostic route answers with `measured` (did the probe run) and `n_considered` (how big
the population was), and `why_unmeasured` when it could not run. `total_errors: 0,
measured: true, n_considered: 4210` is a quiet window; `measured: false` is a probe that never
ran. Those two used to look the same, which was 41 of 83 frustration entries (AF-320). A new
diagnostic route without both fields fails `tests/diagnostic_contract.rs`. A window parameter
is `since_h`.

## Who did it (A4, A5)

Every record names who acted, and never guesses (`api/attribution.rs`, owner 2026-12-23).

- A request runs inside a `Who`: the proven principal and the device it came from. The ledger row
  gets both without any code in your handler.
- An endpoint where someone approves, rejects, edits, cancels or sends an item calls
  `attribution::note(store, kind, id, step, by, reason)`; `approval_cards::resolved` already does.
  `by` comes from `attribution::decider(&headers)`, never the literal `"owner"`.
- Work handed to a spawned task goes through `db::interactions::spawn` or `carry`, or its writes
  lose their actor. A background job registered in `runtime_jobs` writes as `system:<job>`.
- Something a person can open later (a worker, a chat, a Work terminal) stores
  `attribution::origin()` as `created_by` and serves it through `attribution::made_by`. It names
  the human even when a worker made it. `CC_CREATOR` is a device name, not a person.
- A script or hook that calls the API sends `X-Amux-Session` and `X-Amux-Worker-Token`.
- `GET /api/audit/coverage?since_h=24` says how much is attributed and which caller to fix.

## Work that outlives its request (A4)

A person who starts something, or waits for it, sees how it goes and how it ends. Run it with
`ops::start` (a kind in `ops::KINDS`: tries, time limit, what a restart does) or, when it already has
a durable job, say where it is with `ops::report`. Work that costs money or reaches a person gets
one try. `scripts/async-audit.mjs --check` refuses a detached task in the API that is in neither and not
registered with its reason. How: `docs/design/background-operations.md`.

## tmux

Every `-t` target comes from the exact-match helpers in `backend/tmux.rs`
(`session_target`, `pane_target`). tmux resolves a bare `-t foo` by prefix, so `amux-amux`
matches `amux-amux-frustrations`; `tests/tmux_target_audit.rs` refuses a hand-spelled target.

The control-mode client (`backend/tmux_ctl.rs`) is off unless `AMUX_TMUX_CONTROL=1`: with it
attached, tmux 3.6a segfaulted in `control_notify_session_closed` on 2026-10-29 and took every
worker down (A11).

Request handlers start git and tmux through `spawn_guard`, so a stalled process start does not
hold a worker thread. `AMUX_SPAWN_GUARD=0` in `server.env` plus a restart turns that off (A11).

## Crash and stateful recovery (A11)

Every durable harness change includes recovery at its failure boundary. Use real
SIGKILL/restart tests, preserve failed evidence, adopt completed receipts, and assert no
duplicate delivery or false success. Supervise consumer futures and keep isolation, owner stops
and authorization gates intact. See `docs/harness-recovery.md` and
`scripts/test-harness-recovery.sh`; retaining rows alone is not proof that unfinished work
recovers.

An accepted request has one owner until it is live. `api/request_keeper.rs` keeps the
request and starts the worker again; `runtime_jobs/release_keeper.rs` finds commits nobody is
landing. Both only keep, start and tell: what to do next is the worker's to decide, from facts
it can ask for itself (`amux unreleased`). A new way for a send to fail either says so to the
sender or leaves a queued row; `e2e/chaos/request-durability.mjs` holds every kind of worker
to that.

A scratch terminal ends when its work is proven done, never because it is idle: every request
live, answered or closed, nothing unlanded, queued or landing, no question to the person and no
step it said was next (`release_keeper::finish_scratch`). It stays up for
`AMUX_WORK_DONE_MINUTES` (60) after its last turn ended; `AMUX_WORK_COMPLETE=0` keeps it open;
an idle limit (`AMUX_WORK_IDLE_MINUTES`) stays opt-in. `e2e/chaos/release-durability.mjs` is
the proof.

## Isolated workers (A9)

Isolated means the worker cannot message other workers or be messaged by them, and gets direct
owner-to-CLI transport: no injected prompts, automated schedule/steering, or amux routing,
behavioral hooks or MCP. Passive provider lifecycle observation is allowed for status only: it must not add
context, change permissions, send prompts, or trigger boards. Preserve owner input, delivery
receipts and message history. Explicit owner queuing is transport only. Isolation overrides
stale worker metadata; a restarted raw CLI must not inherit harness routing.

Five owner-configured exceptions reach isolated workers: their schedules, the goal keeper
continuing an owner-set Claude Code `/goal` that is not met (`AMUX_GOAL_CONTINUE=0` opts out),
the one resume a worker gets when a restart cut off its turn or killed the background tasks it
was waiting on (`api/restart_resume.rs`, owner MSG-167612, `AMUX_RESTART_RESUME=0` opts out),
and the worker boundaries in `boundaries.toml` (payments, email, credentials, resources, the
subagent cap), whose guard refuses the same tool calls for isolated workers
(`apply_to_isolated = false` opts out). The guard knows an isolated worker by
`AMUX_ISOLATED_WORKER`. A refusal injects no prompt and routes nothing.

The fifth is the continuation of the owner's own request (guard `auto-resume:`; owner,
2026-12-26: "it gets done no matter what. Scratch workers or named workers"): after a usage
limit, an API error, an account change, a CLI that died inside its turn, or commits left off
main. `AMUX_AUTO_RESUME=0` turns it off at any scope. A worker's message to itself is its own
transport and is delivered: that is how `amux land --detach` reports a refused land.

An isolated worker may have a board (owner, 2026-12-21: "Isolated should still support board,
isolated just means it cant communicate with other workers"). It is off until the owner turns on
the worker's own Board switch; a group or fleet setting never does (`board_unused_in`). Off: the
API answers `board_off` and no message becomes a card. On: it lists, reads and writes the board,
its task-like messages become cards, and its next start carries the board instructions alone
(`isolated_board_context`). The board is never a message: no card note is typed into an isolated
worker, or out of one into another worker (`isolated_card_note_refusal`).

In Messages an isolated worker may post to, and read, its own direct message with one person
(`amux post p:<person>`, stored as `d:<worker>|<email>` and authored `worker:<name>`), so a lane
told to ping someone can (`Who::IsolatedWorker`, verdict `conversation_isolated_direct`). Nothing
else: no channel, group, People conversation, other worker's thread, direct message to a worker,
or listing; those answer 403 naming what is allowed (`conversation_isolated_refused`). Its post is
typed into no worker's terminal and mentions no worker. A person's
reply there reaches it as owner words only, the way an @mention does.

Event subscriptions are not an exception: a `send` subscription into an isolated worker is
refused when it is made or edited (422 `target_isolated`), and a send refused at fire time goes to
the owner in Messages and does not count as a fire. Such a worker's events reach it through the
owner: a `notify` subscription, or its own schedule (`amux wake`) that reads its inbox.

A chat speaks for the owner: a worker's Chat tab or a `chat`-type worker can read, send to,
queue for and leave card notes that reach any worker, isolated included.

## Owner messages

An owner message always reaches the worker. Holding one for the board dispatcher needs
`AMUX_STAGE_OWNER_COMMANDS` on top of forced adherence (owner, 2026-10-29).

## Browser automation

`amux browser route start '{"profile":"<saved-profile>","url":"https://..."}'`, then
`amux browser route state`, `amux browser route shot` and
`amux browser route action '{"action":"click","selector":"..."}'`. Omit `profile` and the route
uses the profile `amux browser for <url>` picks. There are two surfaces, in the `ladder` of
`browser-methods.toml`: the browser (`amux`), then the computer (`cua`, on unless the owner
turned it off). A page that opens on a bot check moves to the computer once by itself. Every
failure carries `next`, and a loop carries `repeating` (`api/browser_next.rs`).
When another worker holds the profile, the Amux backend joins its browser in a tab of your own;
it moves to the computer only if joining fails, or with `"join":false`. The result's `route`
names the backend, the profile, how it was chosen and every attempt. After a handoff, observe
again before acting; uncertain actions are never replayed. Scope refusals remain refusals.
Login-cookie evidence is not live auth proof. `amux browser route goal '{"task":"..."}'` hands a
whole task to an agent method from `browser-methods.toml`. Workers do not drive raw CDP
(owner, 2026-12-24); tests and the sign-in sync still may: `cdp_port` is withheld unless the caller passes
`cdp_reason`, and what it gets is a logging proxy (`api/cdp_proxy.rs`), so the grant and every
page-acting command land in `amux audit <worker>`.

## iCal

Events only (not schedules or board). `GET /api/calendar.ics` locally. The S3 key is random and
lives only in `server.env`; never commit the URL (the repo is public).
