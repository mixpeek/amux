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

## The message or charge itself, read from its record

A card filed before the head, or by the classifier, names a record ("TCH-816") without showing it. `api/needs_you_record.rs` reads that record each time the card is opened (`GET /api/board/<id>` returns `owner_record`). The card detail and the triage panel show it above the card's own text.

| card | shown |
|---|---|
| held email, outbound, chat, social post | recipient, channel, sender, subject, reason, what it answers, opening lines (900 characters, quoted thread left out) |
| CRM drafts, or a card that names `TCH-` ids | first five people and messages, counts by channel and state, how many more |
| CRM sequence | who is enrolled, channels, senders, send window, the copy of each step |
| spend grant | amount, payee, purpose, when it lapses |
| a worker's money question | amount and payee marked missing; any figure the worker wrote is quoted as the worker's words |
| publish | title, file or app, who can see it, a link to look first |

- Reading never approves, edits, withdraws, consumes or expires a record, and writes nothing to the card. No model call, no backfill.
- A field the record lacks says "missing" and why. Nothing is inferred.
- A member with a limited view gets only the record the card is linked to, not contacts named in its words.

## Filing an ask: it must say what it needs

Owner, 2026-12-21: needs-you is only for money and outbound comms, and a card says explicitly what it needs. A worker's ask is refused unless `waiting_on` carries the decision:

| ask | required in `waiting_on` | refused with |
|---|---|---|
| a spend (`ask_type: budget`) | `amount` (with a number), `payee`, `purpose` | 422 `needsyou_ask_incomplete`, `missing: [...]` |
| an outside send (`customer_outbound`) | `message`: a stored message id (`OUT-`, `TCH-`, `SEQ-`, `apr_`) that exists. An id named in the question or text also counts | 422, `missing: ["message"]` |
| a question offering (a)/(b) or option 1/2 | `options`: two or more, shown as buttons | 422, `missing: ["options"]` |

- The rule holds on every door a worker files through: `POST /api/board`, a PATCH into needsyou and the turn-end classifier. The classifier sends the worker the recipe instead of filing a card. Each refusal logs `needs_you_ask_incomplete` (door=create or patch) or `owner_ask_incomplete_returned`. The refusal's `how` gives the exact JSON to send.
- Asks amux builds from a stored record (held email, outbound, CRM, grant, land, publish) already carry it and are exempt (`needs_you_head::templated`).
- The owner's own moves are never refused.
- A button sends the choice to the worker and records it on the card, which then leaves needs-you.
- A batch lists every message: the first five, then the rest folded and scrollable.

## Contract reviews

A contract review that failed its last round, and a worker's `cannot_satisfy`, used to move the card to the owner. Both now pass the same money or outside-send test. Under the default setting:

- The third failed review returns the card to its worker as `todo`, with the findings and the two ways out: fix the work, or open a new card with a contract that can be met and discard this one. Log verdict: `contract_review_returned_to_worker`.
- A failure after that parks the card in `backlog`, so it cannot keep buying reviews.
- `cannot_satisfy` returns the card as `todo` with the reason. The frozen contract does not change.

## Reconcile of the open cards

The pass runs once per server start, 90 s after boot. It is idempotent.

- It keeps money and outside-send cards, with the head.
- It returns every other worker-owned card to its worker as `todo` with the note.
- It takes non-money land requests off the board (archived; the approval link still works).
- It leaves owner-authored cards alone.
- It logs one line per card (`needs_you_backfill_kept|returned|land_off_board`) and a summary (`needs_you_backfill_done`: measured, n_considered, per-worker kept/returned, model calls). It also writes `~/.amux/logs/needs-you-backfill.json`.
- It lists, and does not move, every kept card that would fail the filing rule above: `incomplete` in the summary line, and `incomplete.cards` (card, worker, title, missing fields) in the report file. One `needs_you_backfill_incomplete` line per card. Whether to send them back is the owner's call.

## Eval

`scripts/needs_you_eval.py` gives the helper model (haiku) each card as a reader with no context. It asks whether the reader could decide from the card alone, and for a 1-5 score.

| set (12 cards each) | mean score | decidable |
|---|---|---|
| mixed sample, before | 2.58 | 1 of 12 |
| cards that stay (money and outbound), before | 2.83 | 2 of 12 |
| same 12, after (template head, no model rewrite) | 3.17 | 3 of 12 |

Rescored 2026-12-22 with the same judge. Set 1 is the 12 cards above; set 2 is 12 unseen open cards picked by hash order, scored once per step and never tuned against.

| step | set 1 mean | set 1 decidable | set 2 mean | set 2 decidable |
|---|---|---|---|---|
| before | 2.83 | 2 of 12 | 2.58 | 2 of 12 |
| head plus the record read at GET | 3.08 | 4 of 12 | 2.67 | 2 of 12 |
| plus the filing rule (same cards) | 2.92 | 4 of 12 | 2.42 | 2 of 12 |

The filing rule cannot raise these numbers: it applies to new asks, and none of these 24 cards carries `waiting_on` fields. Their renders are unchanged except for batches, which now list every message. The last row's movement is the judge's variance on the same text. The gap is in the data: money asks with no amount or payee (7 of 24) and sends that name no stored message (3 of 24). The reconcile lists those cards for the owner, and new asks cannot be filed without the missing fields.

What the judge missed after the template head, before the record read:

- Held emails filed before this change carry no body lines; new ones do.
- CRM touch approvals do not include the touch copy.
- Classifier asks get their model rewrite live, which the offline render above does not run.
