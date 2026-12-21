# Needs you: only money and outside sends, each card decidable on its own

Owner, 2026-12-20:

- "board items that need you need to be more explicit on what it is ... if ur a user with no context can u understand and make a decision"
- "The bar for needs:you is still much too low it should only needs you for money and outbound comms"

## What reaches the owner

A card may sit in `needsyou` only when its reason is in `AMUX_BOARD_BLOCK_REASONS`. That is a scoped setting (worker > group > global > process env) with the default `money,outreach`. It is the same key the backlog-park rule reads (`api/board_block_reasons.rs`).

- **money**: `ask_type: budget`, spend grants, and land approvals whose diff touches billing, vault or payment paths.
- **outreach**: `ask_type: customer_outbound`, held email, outbound, CRM touches, publishes, chat bridge replies, and booked demos.

Every door asks `needs_you_head::admitted`:

- **Create** (`board_store::create_issue`, every filer): a non-owner card for any other reason is stored as `todo` for its worker, led by "Returned to the worker: decide this yourself; the owner is asked only about money or outside sends." Log verdict: `needs_you_refused_on_create`.
- **Move** (board PATCH): a worker's move into needsyou for any other reason gets 409 `needsyou_reason_not_allowed` with the same note, and the card stays with its worker. Log verdict: `needs_you_refused_on_patch`. The owner's own moves and cards are never refused.
- **Turn-end owner-ask classifier**: owner decision, owner-only access, production data and foreign push no longer file a card. The worker is steered once to decide and continue. Log verdict: `owner_ask_returned_to_worker`.
- **Schedule failing**: filed as a `todo` on the schedule's worker. The title names the schedule.
- **Owner-gated land approvals**: approved at `/#land-approve=<patch-id>`, the link the gate hands the worker; `GET /api/land/approvals` lists them. Only a money diff also files a needs-you card. Log verdict: `land_approval_no_card`.

One exception sits outside the setting: the production-change notice (`a1_notice`). `prod_change.rs` reads that notice leaving needs-you as the owner's approval. Filing it anywhere else would approve a production change at once and skip its 30-minute veto window.

A returned card or a steer approves nothing. Both say so: no deleting, overwriting or migrating production or customer data, no credential the worker was not given, no push over someone else's commits. A card tagged `prod-change` that failed its live check also stays, because returning it would lift the hold.

Not covered yet: contract-review escalation moves cards through `db/advance.rs`, which this gate does not check.

## The head on every card that stays

```
Decide: <the question, naming the concrete thing>
Why it is yours: <It spends money. / It sends something to people outside the company.>
Yes means: ...
No means: ...
If you do nothing: ...
Act here: <dashboard address>/#issue=<id>  (or /#land-approve=<patch-id>)
```

- One formatter (`api/needs_you_head.rs`) builds it at both doors.
- Template cards (held sends, land, grants) are computed from their typed ask, with no model call. Held email adds the first four lines of the body.
- Classifier asks are a worker's free text. Each gets one helper-model rewrite (`AMUX_HELPER_MODEL`): title plus decide/yes/no/nothing lines. The original title and text stay below the head.
- Titles may not say "this" and may not carry a sha or a bare id.

## Reconcile of the open cards

The pass runs once per server start, 90 s after boot. It is idempotent.

- It keeps money and outside-send cards, with the head.
- It returns every other worker-owned card to its worker as `todo` with the note.
- It takes non-money land requests off the board (archived; the approval link still works).
- It leaves owner-authored cards alone.
- It logs one line per card (`needs_you_backfill_kept|returned|land_off_board`) and a summary (`needs_you_backfill_done`: measured, n_considered, per-worker kept/returned, model calls). It also writes `~/.amux/logs/needs-you-backfill.json`.

## Eval

`scripts/needs_you_eval.py` gives the helper model (haiku) each card as a reader with no context. It asks whether the reader could decide from the card alone, and for a 1-5 score.

| set (12 cards each) | mean score | decidable |
|---|---|---|
| mixed sample, before | 2.58 | 1 of 12 |
| cards that stay (money and outbound), before | 2.83 | 2 of 12 |
| same 12, after (template head, no model rewrite) | 3.17 | 3 of 12 |

What the judge still misses after the template head is the message itself:

- Held emails filed before this change carry no body lines; new ones do.
- CRM touch approvals do not include the touch copy.
- Classifier asks get their model rewrite live, which the offline render above does not run.
