# The decision record: one capture, two uses

Owner, 2026-12-23: put every enterprise software on amux, with people and agents editing
together; store every interaction, override, approval and denial; then offer customers a model
trained for their task, use case or industry. "Capture ... store with attribution with the
double effect that it's good for policy rules."

So amux keeps one attributed record of every decision about something a worker proposed. The
same rows suggest policy rules and, with consent, become training examples.

Built from the existing primitives (A1): it is part of the one record (A12), settings are scoped
environment, and a rule is a standing approval. Vision: A1, A3, A4, A5, A12, A13, A15.

## What amux had on 2026-12-23

Measured on the owner's Mac, from table shapes and counts.

| Record | Size | Use for training |
|---|---|---|
| `task_episodes` | 5,317 attempts since October 6, with start and end commit, model, outcome and transcripts | Strong. Uncommitted files at the start are counted but not saved |
| `trace_archive` | 31,111 agent conversations, 2.3 million tool calls | Strong, but stored without masking |
| `_amux_ledger` | 5.3 million rows since November 16 | Proof only. It stores hashes of inputs and outputs |
| Interactions in the newest 200,000 ledger rows | 44,094, of which 60% name no actor | Weak |
| `outbound_requests` | 51 requests: 10 rejected, 2 with a reason; 3 edited | The right shape, very few |
| Live document edits | The author is dropped when the edit is saved | Lost |

## What each row keeps, and why

Fields marked **now** cannot be recovered later, so they are stored when the decision is made.

| Field | Why | |
|---|---|---|
| Proposal, exactly as first written | One half of every comparison | now |
| Final text | An edit is a preference, a correction and a cost at once | now |
| Decision, and whether a person, a rule, a clock or the worker made it | Only a person's judgment is a label | now |
| Reason, in the person's words | Carries far more than yes or no | now |
| Who decided, and how that was proven | Disagreement and expertise are signal | now |
| Seconds on screen, and decisions made in the hour before | Shows an approval nobody read | now |
| Model and conversation that wrote it | Identifies the policy being learned from; joins the full context | now |
| Task attempt | Joins the starting state, environment and memory hash | now |
| Consent in force, and its source | Cannot be backdated | now |
| Requests nobody answered | Without them only the reviewed ones are seen | now |
| What happened afterwards | Sent, failed, replied, reverted: the result that matters most | joined by id |
| Which exports carried the row | A deletion can reach every copy | on export |

Not captured yet: the options a router offered with their probabilities, step-level grades,
external responses for replay, and token
probabilities (only useful once amux serves its own model).

## What the research says to guard against

- **An approval alone is weak.** People approve about 97% of agent prompts; in a test of 1,053
  people they caught 13.6% of dangerous commands, falling to about 5% after 50 prompts
  ([Anthropic, 2026](https://claude.com/blog/auto-mode-default-in-claude-code)). `readiness`
  flags a workflow approved unchanged over 95% of the time.
- **Raw edits can teach mistakes.** Over 45% of edited clinical outputs held facts absent from
  the input ([2611.12904](https://arxiv.org/abs/2611.12904)).
- **Reward what happened, not what passed.** Maintainers merged about 24 points fewer patches
  than tests passed ([METR, 2026](https://metr.org/notes/2026-03-10-many-swe-bench-passing-prs-would-not-be-merged-into-main/)).
- **Keep failed steps.** A model learned to emit broken tool calls to avoid a penalty
  ([Cursor, 2026](https://cursor.com/blog/real-time-rl-for-composer)).
- **How many:** 100 to 200 examples to test a reward, 200 to 5,000 for a usual run
  ([AWS](https://aws.amazon.com/blogs/machine-learning/reinforcement-fine-tuning-on-amazon-bedrock-best-practices)).
  No primary source was found for a narrow business task.

[ATIF 2.0](https://raw.githubusercontent.com/harbor-framework/harbor/main/rfcs/0004-trajectory-format-v2.md)
(December 2026) is an open format for agent trajectories with approval, authority, reason and
reviewer. An ATIF export is the next format to add. The parts read had no field for time on
screen, choices offered or consent.

## Leaving the box

Owner, 2026-12-23: "training is only available in amux concierge ... data collection happens on
the box either oss or cloud it just doesn't leave unless we do it with them". So every amux
captures, open source and cloud alike, and nothing in amux sends a record anywhere. An export is a
file on the same box, made for a Concierge engagement its owner agreed to.

`POST /api/decisions/export` is the owner's alone. Every row withheld is counted by reason.

1. **A proven person decided it.** A rule, a clock, a worker or an unproven caller is not a label.
2. **Consent.** `AMUX_TRAINING_CONSENT` is unset (nothing leaves), `own` (models for this
   organization) or `shared`. It must be in force now and have been in force when the decision
   was made, unless the owner includes earlier rows knowingly.
3. **The writing model's terms.** Anthropic, OpenAI and Google each restrict training on their
   models' output, and the texts do not fully agree with each other. `labels` exports the
   decision and the reason with no model text. `edits` and `judged` carry model text and need
   `provider_terms_cleared`. This is not legal advice: ask each provider in writing.

Deleting a decision removes its row and its line from every export, and says that a model already
trained on it must be retrained.

## Before this is sold

- amux's privacy page (October 21) and terms (October 20) say customer content is used only to
  run the service. Collecting on the customer's own box fits that. Training happens under a
  Concierge agreement, which has to say what leaves, what it trains and who may use the model.
- "State of the art" is a claim about a benchmark. Each workflow needs a held-out test set, split
  by customer and time, before any such claim.
- Training runs cost money, so each one is the owner's decision.

## Order of work

1. This record: every approval kind, outcomes, rule suggestions, readiness, export.
2. Live documents: workers edit through the shared document as themselves, each edit keeps its
   author, and a person's change to a worker's text becomes a decision here.
3. A reason prompt and time on screen in the dashboard's approval views.
4. Office apps: paused by the owner on 2026-12-23, prepared for later. In the spreadsheet app every
   action, by a person or an agent, is a command with a stable id that passes one journaled function
   (`Session::execute`), which is where a shared document would connect. Its undo keeps whole
   snapshots, so undoing only your own change needs work. Its browser build tells the page only
   about opening, saving and unsaved changes. The other apps' engines were not checked.
5. Apps: a shared record layer, so an app gets history, permissions, approvals and this record
   without building its own. Today each app has its own database and users.
6. Replayable tasks: the starting files of every turn are kept since 2026-12-24
   (`turn-capture.md`). Masking transcripts and files before export is still to do.
