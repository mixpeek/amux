# Handing tasks between workers: one shared record, explicit grants

Owner, 2026-12-13: "the converse ... creates and maintains its own ledger
independent of the board for the worker ... figure out what the best practice
is ... sending tasks to make sure they get picked up, and workers should if
they need to be able to turn on the board of another worker, but that should
obviously be explicit ... test all of this yourself and verify against your
own criteria".

## What current practice says (researched 2026-12-13)

- **The receiver issues the task id and an immediate receipt.** A2A (task ids
  are server-generated; `SendMessage` returns a Task) and MCP tasks
  (`CreateTaskResult` "as soon as possible"):
  https://a2a-protocol.org/latest/specification/ and
  https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/tasks
- **A closed state machine, with refusal as an explicit answer.** A2A has a
  terminal `rejected` state, and MCP's terminal states do not transition.
- **Polling is the guarantee; notifications are an optimisation.** MCP: do not
  rely on status notifications.
- **A duplicate send collapses on a key the sender creates**, as with Stripe
  idempotency keys and Temporal workflow ids.
- **A claim is a lease that expires**, as with the SQS visibility timeout and
  Temporal heartbeats. Work held by a dead worker comes back.
- **One shared task record.** Agent-local lists are views of it. GitHub's
  Copilot coding agent treats the issue as the task. Private ledgers are cheap,
  but they drift, and nobody can tell that a task was lost.
- **Scoped, explicit, audited delegation.** MCP binds tasks to the caller's
  authorization. Delegation only narrows authority, and is time-bounded and
  revocable (RFC 8693 `act`; the attenuation drafts are not yet consensus).
  Every state change records who made it.

## The criteria, and amux against them

Scored before and after this change. "Code" means read from the source.
"Test" means a test that fails if the property breaks.

| # | criterion | before | after |
|---|---|---|---|
| 1 | A sent task gets an id and an accepted or refused receipt at once | Met. `amux send` returns a delivery receipt; a board create returns 201 (new) or 200 (folded) with `card_created` (CLAUDE.md board section) | same |
| 2 | A retried send with the same key makes one task | Partly met. Sends dedupe on `msg_id` (outbox replay, Chat and sidecar `chat_seen_msg_ids`). A card create has no key; semantic intake folds near-duplicates by judgment | same |
| 3 | A closed set of states; refusal is explicit | Met. Board statuses are fixed, `done` needs evidence, and refusals carry a `code` (`cross_board_delegation_forbidden`, `board_off`). Reopening a done card is allowed on purpose (done is not verified) | same |
| 4 | A claimed task whose worker dies comes back | Met (code). Cards carry a lease (`lease_expires_at`), and `runtime_jobs/board_drive.rs` treats a lapsed lease as free to offer again. `e2e/board-lease-age-ticks.spec.ts` covers the lease age shown, not the redelivery | same |
| 5 | Repeated failures land in a visible place | Partly met. `needsyou` and `blocked` are the attention views; there is no automatic dead-letter count | same |
| 6 | Polling alone reaches every state | Met. The board API is the truth; SSE is an optimisation with a polling fallback (`.claude/rules/sse-realtime.md`) | same |
| 7 | No half-sent task after a crash | Met. Harness recovery tests (`docs/harness-recovery.md`, `scripts/test-harness-recovery.sh`) | same |
| 8 | **One record holds the task**; local lists are views | **Not met.** A worker whose board was off was refused with "Keep task state in your own files", which made every such worker, Converse included, keep a private ledger | **Met for any worker that turns its board on.** The refusal names the explicit switch. Converse puts tasks on the worker's board and offers `worker_board enable` instead of a private list. Isolated workers still have no board, which is the owner's call |
| 9 | Writes from another agent need an explicit, scoped grant | **Not met.** Any worker could PATCH any worker's `board_enabled`, with no reason and no record | **Met.** A peer may turn a board on only with a reason, within its send reach, never for an isolated worker, and the grant is recorded on the target (`AMUX_BOARD_GRANTED_BY`). Turning a peer's board off, or back to inherited, is the owner's. Test: `a_worker_turns_on_a_peers_board_only_explicitly` |
| 10 | Every change records a verified actor | Met. `X-Amux-Session` is stamped server-side and the board keeps a log. A grant also logs `verdict=board_granted_by_worker`, and a refusal logs `board_grant_refused` | same |

## The design

- **The board is the one task record.** A worker that needs to track or
  receive work turns its board on explicitly, or a peer does it with a
  reason: `PATCH /api/sessions/<w>/config {"board_enabled": true, "reason":
  "..."}`. The board it gets records only. It never types into the worker
  unless the owner set `AMUX_BOARD_STEERS`, so a grant cannot take over a
  worker (owner, 2026-11-03: "board tasks even if enabled shouldnt
  intervene").
- **Handing work over** stays as it was. A routed request (`request_to`, with
  `AMUX_BOARD_DELEGATION` on for both workers) puts the card on the
  receiver's board, which offers it at the receiver's next turn and calls
  back the requester. A send (`amux send`) is a delivered message with a
  receipt. A receiver with no board gets a refusal that names how to give it
  one; the task is never silently dropped.
- **Converse** speaks for the owner. Tasks the owner gives by voice go on the
  worker's board. If the worker has none, Converse says so and offers to turn
  it on. `docs/design/converse-expectations.md` stays as the owner's
  specification for Converse, not a task tracker.

## Not done, deliberately

- No idempotency key on card creation. Intake's semantic folding covers most
  duplicates, and a key would be a new API contract. It stays open.
- No expiry on a grant. A board that records only does no harm left on, and
  the owner sees the grant and can switch it off. Revisit if grants pile up
  (`grep AMUX_BOARD_GRANTED_BY ~/.amux/sessions/*.env`).
