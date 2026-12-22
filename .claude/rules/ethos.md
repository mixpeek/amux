---
description: Gut-check for every new feature or enhancement in amux. Read before building.
---

# The amux ethos

**The harness gets better as the models get better. Get out of the model's way.**

Every feature either compounds with model capability or fights it. Run these
checks before you build and again before you call it done. Full incident history
and worked examples: `docs/ethos-incidents.md`.

## The 10 rules

**1. Does capability reach the model, or only exist?**
Who receives this by default, without opting in? Prefer opt-out over opt-in.
When you exempt something from a loop, name what still reaches it. A view must
share the predicate of the mechanism it describes. A caveat about a whole set
belongs at the top level, never inside one arm.

**2. Are you calling the model for something you could just compute?**
Spend model calls on judgment, not string manipulation. A throttle on a model
call usually means the call was wrong.

**3. Can the model comply honestly, or does the design force a lie?**
For every constraint, is there a truthful path forward in every legitimate
state? When a gate does not fit, fix the item's type, not the truth.

**4. Would a wrong answer be detectable from the data you keep?**
When this goes wrong, what will someone see, and will they see it where they
already look? Any output that can read zero or empty must publish, in the same
payload, whether the measurement ran. Ask what your comparison cannot express
(a diff has no MOVE, a count has no identity, a status code has no operand).
Before believing a negative, say what a positive would look like and confirm
the probe could produce it. A wrong answer is rarely wrong-LOOKING, so name what
should appear BESIDE the answer if the probe really ran and check for THAT: a
count beside a zero, a hash beside "adopted", a PASS line beside a green suite,
a key listing beside a None.

**5. Does it accumulate, or does it discriminate?**
At 100x the current volume, is this still coherent? If it becomes a log, it
needed to split, not append.

**6. Is the audit trail real, or just claimed?**
Grep for the thing the docstring promises. Walk every constraint's documented
escape using only the sanctioned tooling. Make the honest path the easy path.

**7. Can your check actually fail?**
Test the shipped code path, not a paraphrase. After any deletion, ask what would
still be green if you broke it. Every name you CALL must exist, and every name
you DEFINE must not already (`tests/dashboard_assets.rs` checks this for the
dashboard). A check pinning the wrong layer is exactly as green as one pinning
the right layer. When a totalizing word appears in your description (whole, all,
every, blanket, total), test at the widest scope the mechanism touches.
The way to know is to break it: `scripts/mutate.sh run <file> <old> <new> --
<command>` applies one exact string, runs your command, and reverts in a trap
even if the command is killed. Use it rather than `cp file bak`, which is a
whole-file write and on this shared checkout has reverted a peer's in-flight
work twice (AMUX-3670, AF-284). Naming it here because it existed for four days
and reached neither of the two lanes that mutate most, which is rule 1 applied
to a rule.
**A GREEN MUTATION CAN MEAN REDUNDANCY RATHER THAN COVERAGE.** Mutate ONE rule at
a time and require the suite to NAME that rule. If reverting rule A leaves you
green because rule B covers it, you have not tested A, you have tested A-or-B
(mixpeek-frustrations, 2026-09-04). That is fine as a safety property and it is
not coverage, and the difference only shows up on the day somebody deletes B.
The trap is that the suite reports STRONGEST exactly where the rules are most
redundant, which is where somebody is most likely to simplify one away as a
duplicate. Three instances in one day: two overlapping regexes in the shared
git-guard where reverting either alone stayed green and only reverting both
reddened three cells; a test grepping the CONDITION `$CANARY_CODE = 1` rather
than the OUTCOME, where the condition also guards a second block and survived a
mutation that collapsed the thing it selects; and a test matching its own label
inside a comment written in the same sitting. Count the OUTCOMES (distinct
labels, distinct titles), not the guard.

**8. Are you deciding something that is the human's to decide?**
Whose data is this? Would they recognise the change as theirs? Report and
recommend; do not sweep.

**9. Does every turn amux starts earn a model turn?**
A nudge, continue, re-prompt, wake or notice into a worker is a full model turn
over its whole context (about $0.60 at Opus list price on 2026-12-03). Before it
is sent, compute what changed since the last one; if nothing did, send nothing
and log a verdict that says why. Progress is WORK (an edit, a write, a commit, a
land, a send, an API write), never a read-only check, or a lane that answers
each prompt with one status read resets every bound. Every producer that starts
turns names its stop condition and its backoff. Measured 2026-12-03: the goal
keeper sent amux-app 47 continues in a day to a goal whose every remaining step
needed the owner, and mxp-decomp 56, because one status check per reply counted
as progress and the stall check never ran on isolated lanes. The usage report's
"Deliveries" table (`/api/usage/report.md`) counts what each producer sent.

**10. Is amux the thing in the way?**
When work is stuck, suspect the harness before the worker. Five tests (owner,
2026-12-22: "Amux should be getting out of the way"):
- **Does amux invent a wait on the owner?** Nothing turns a worker's words into a
  question for the owner. Only his boundary reaches him: money, anyone outside
  the company, customer or production data, what cannot be undone beyond a
  worker's own lane, and the approvals the server enforces. The worker decides
  the rest and records why.
- **Does finished work ship first?** The path from a green commit to live goes
  ahead of every build, test and check that has not finished. Landed is not live.
- **Does anything wait without a cause it can name?** A queue place, a date or a
  hold says what it waits for. When that clears, or was never there, the work
  starts by itself.
- **Does amux spread one request over several workers?** The worker the owner
  asked does the whole request, with its own subagents for more hands. No text,
  router or default tells it to hand part of it to a peer.
- **Does a list come from its source?** Models, tools and accounts are read live
  and offered only when they work for this account. A new model needs no amux
  change to appear beside its own family.

## Applying this

Before building: 1, 2, 3, 5, 9, 10. Before claiming done: 4, 6, 7. Before touching
anything you did not create: 8.

**The compounding question:** when the next model is meaningfully better than
this one, does this feature get better with it, or does it become the ceiling?

## Known deviations

| ID | Issue | Status | Exit |
|---|---|---|---|
| D1 | Terminal-scraping as control plane | Mitigated. Report endpoint outranks scrape; scrape is fallback for hookless/crashed lanes | Every consumer reads reported state; scrapers demoted to liveness only |
| D2 | amux answering prompts on model's behalf | Mitigated. Policy set once via prefs (`rate_limit_action`, `resume_mode_action`, `account_switch_action`). Only these three prompts, per the owner. The third (owner request 2026-12-09, AF-1747): amux's own login rotator switches the machine-wide Claude login, and Claude Code then parks every older session behind an Exit-default account dialog, so the harness answers what the harness caused. Navigation reads the rendered options, never a key count | Claude Code exposes rate-limit state via hook/JSON; delete pattern table |
| D3 | Hardcoded weak-model helpers | Fixed. `AMUX_HELPER_MODEL` in server.env | Exit met |
| D4 | Caps on what model may see | Fixed. `AMUX_OBS_EVAL_CAP`/`AMUX_OBS_STATE_CAP` in server.env | Revisit defaults as windows grow |
| D5 | Auto-compact at hardcoded 50% | Mitigated. Pref `auto_compact_threshold` (0 disables) | Models manage own context |
| D6 | Two terminal backends (tmux + herdr) | Accepted. One resolver seam; CI covers tmux only | AgentRuntime seam replaces per-site branches |

## Decisions (do not re-litigate)

**Board state via turn-boundary delivery, not pub-sub.** A session cannot
consume an event faster than its next boundary. The fix is per-case triggers
with named consumers and dedupe keys, not a firehose.

**No CRDT for the board.** The board's property is that every mutation is
attributed and gated. `rev` is a concurrency check whose failure is the
product. CRDTs are for concurrent text editing where merge IS the product.
