<!-- rules: root owner=amux-vision -->
# amux vision

The source of truth for what amux is for and the rules every change keeps. Binding for every
person and agent working on amux. Owner: `amux-vision`. Root `CLAUDE.md` says how to work
here; each folder's `CLAUDE.md` says what is true of that folder. Neither restates this file.

- **Before you build anything,** find the invariants your change touches and name them in the
  commit body and on the board card: `Vision: A2, A5`.
- **If your change cannot keep an invariant, stop** and raise it with `amux-vision` (or the owner).
  Do not route around it.
- **If something here is wrong, change it here,** in its own commit. Rule files cite
  invariants by id and never restate them, so nothing else needs editing (A10).

## North star

**amux lets one person run a company with AI workers.**

The owner sets direction and makes the calls only they can make. Workers do the rest: they
build the product, run go-to-market and support, and handle the owner's admin. amux is where
the owner and the workers meet. It shows the owner what every worker is doing, carries the
owner's intent to them, and holds them to the owner's rules, from a desk or a phone.

**Everything lives in one system, so anything can improve itself.** Messages, logs,
conversations, steering, chat, the board, schedules, memories, files, email, the CRM, the
browser and computer use all run through one amux server and one store, every action
attributed to the person or worker who took it (owner, 2026-12-11). That is the product. A
worker can read what any process did, measure it against a goal, change it and prove the change
live, and a person can step in at any point with full context. So a self-improvement factory
can be built for anything: a loop that learns, gated by boards, bound by policies and roles,
worked by people and workers together, with a human in the loop only where judgment is needed.

**amux builds closed loops.** The aim is a software factory, in the sense of Factory or
Cognition: work runs from intent to a verified, live result, and what happens in production
(failures, friction, the owner's feedback) flows back in as the next piece of work, with no human
in the loop except for the owner's own decisions. A loop is closed when its output is measured
against the goal, and a miss starts the next turn on its own: a red main makes a card, a
frustration becomes a fix, a failed deploy rolls itself back.

**amux gets better as models get better.** It gives the model context, tools and reach, and
gets out of its way. A better model makes amux better. It never makes part of amux obsolete,
and amux is never the ceiling on what the model can do.

## What one system makes possible

Each part below exists today in some form; **Direction** marks what is not built yet. Each one
is built from the eight primitives (A1).

- **One record.** Every message, send, turn, tool call, commit and browser or desktop action
  is written where every other worker and the owner can read it: history, the email and
  outbound logs, `amux audit`, the interaction ledger, the land receipts, the server log. A
  worker learns from the same record a person reviews (A12).
- **Gates and policies.** The board gates a card's status on evidence. The land gate decides
  what reaches main. `boundaries.toml` refuses tool calls (payments, email, credentials,
  resources). Approval holds stop every outbound message until the owner decides it, and the
  owner's answers are remembered as standing approvals. Scoped environment (worker > group >
  global) sets policy per worker without code. Groups decide who may message whom; the admin
  group carries the owner's reach (A14).
- **Multiplayer.** People and workers use the same primitives. The owner and invited members
  act in Messages, channels and the dashboard; workers message within their groups, hand work
  to each other, and unblock each other. A request handed from one to the next keeps its chain
  to the commit that finished it (`amux requests`) (A15).
- **A human in the loop, with everything in view.** A worker asks the owner one question, with
  what unblocks it, and only on what is the owner's (A3). The owner answers from a desk, a
  phone or by voice (Converse). Browser and desktop use runs off the owner's screen and logs
  every step with its screenshot, so the owner can see exactly what a worker did and take over
  (A16).
- **Lineage and provenance.** A send carries its true origin, stamped by the server. A commit
  carries the request it serves, the worker and the conversation that wrote it
  (`Amux-Request`, `Amux-Session`, `Amux-Conversation`, `Amux-Trace`). A tool call made for a
  person carries who it was made for (`converse:<worker>`). A reader can walk from a request
  to the live commit and back (A13).
- **Verification for every task.** Done needs evidence (`VERIFY.md`); verified needs the
  change proven live; a land replays the change onto main and runs its tests, its e2e specs and
  a review; every deploy wakes the author to check it in production (A17). **Direction:** the
  rules that decide authority become one decision function per surface, modeled in Lean and
  held to the code by differential tests, with user policies in a language whose meaning is
  proven (`docs/design/formal-policy.md`). Then a rule can be as expressive as the owner needs,
  because a check holds it.

## Invariants

### A1. Eight primitives, no ninth

amux is built from workers, board, messages, schedules, files, groups, memories and
environment. A new feature is configuration of these plus the surface that shows it. A request
that seems to need a ninth primitive means the design is wrong.

### A2. Get out of the model's way

A change gives the model context, tools or reach. It never does the model's job for it. Ask
before building: when the next model is better, does this get better with it, or does it have
to be torn out?

- Build what the model cannot get by itself: where the work is, who else is working, what the
  owner decided, credentials and their limits, a durable record, a way to reach the owner.
- Do not build a scaffold over something the model will learn to do: orchestrating its
  reasoning, splitting its tasks for it, retrying its judgment, scraping and second-guessing
  its output.
- When the model's own harness offers a capability, amux uses it rather than building its
  own. Workers managing other workers did worse than letting Claude Code run its own
  subagents.
- A workaround for a model's weakness is deleted when a model no longer needs it. The ethos's
  known deviations (`.claude/rules/ethos.md`) are the list to watch.
- Every turn amux starts costs a full model turn over the worker's whole context, so amux
  starts one only when the model has something new to judge. A nudge, continue, re-prompt or
  wake first computes what changed since the last one; when nothing did, it sends nothing
  and says so in a verdict. Progress is work (an edit, a commit, a land, a send), not a
  status check. Owner, 2026-12-03: "make sure amux capabilities dont introduce excess tokens
  needlessly and get out of the models way". Ethos rule 9 is the check.
- amux is never what a worker waits on. It invents no question for the owner, puts finished
  work ahead of unfinished work on the way to live, starts work whose reason to wait is gone,
  and reads its lists from their source. Owner, 2026-12-22: "Amux should be getting out of the
  way". Ethos rule 10 is the check.

### A3. The owner's attention is the scarce resource

amux spends it only on what is the owner's to decide: money, anyone outside the company,
production data, direction, and the `[owner]` paths in `scripts/review-tiers.txt`. Everything
else gets done without asking. A gate the owner set is never bypassed.

### A4. Nothing happens silently

Every action is attributed to who did it. Every claim of done carries evidence (`VERIFY.md`).
Every failure shows up where the owner and a sweep already look: a bug fix brings the fix at
the root cause and a log signal so the next instance announces itself.

### A5. An instrument says whether it measured

A diagnostic that can read zero or empty also reports `measured` and `n_considered`, so a
quiet window and a probe that never ran never look alike. Enforced by
`crates/amux-server/tests/diagnostic_contract.rs`.

### A6. Work is done when it is live on main

Everything lands on `origin/main` through the land gate: no branches, no forks, no hand-built
binaries. A request is finished when its change is live, or when it is closed with a reason.

### A7. One amux, everywhere

The server is the same code on a Mac and in the cloud: no `if IS_CLOUD`. Differences come
from environment and gateway headers. The dashboard, the Mac app and the phone are surfaces of
the same state.

### A8. Reuse the paradigm that exists

A folder is the file view, a prompt is the shared dialog, a list is the existing list. A
missing hook is added to the shared one. A second copy drifts from the first on every later
change.

### A9. Isolation means isolation

An isolated worker gets direct owner-to-CLI transport: no injected prompts, no routing, and no
messages to or from other workers. It has a board only when the owner turns that on. Only the exceptions the owner configured reach it (`crates/amux-server/CLAUDE.md`).

### A10. One source per fact

Each fact has one source. Everything else links to it or computes it from it. A copy that
must be kept in sync is a defect.

### A11. A change to shared infrastructure is proven against the failure it can cause

The tmux server, the deploy pipeline, the land gate and the outbox are shared by every
worker. A change to one is tested against how it can fail the whole fleet, and ships with a
way to turn it off. On 2026-10-29 a tmux control client passed every test and still crashed the
tmux server holding every worker.

### A12. One record

Everything amux does, and everything a worker does through it, lands in amux's own record,
attributed. Nothing goes around it: no direct SMTP or provider API for a send the email API
carries, no unlogged browser or desktop drive, no side store. A path that bypasses the record
is a defect even when it works.

### A13. Every action has provenance

For any action a reader can answer who took it, for whom, from which request, through which
surface, and what it produced, and can walk from the request to the live result and back. The
server stamps the origin; text inside a message cannot set it.

### A14. A rule that matters is a check

A rule that decides authority (who may send, spend, merge, message or act as whom) is decided
by one function, the code cannot route around it, and a gate holds it that can fail. A rule that
lives only in prose is a check not yet written. Policy that changes often lives in configuration:
scoped environment, groups, standing approvals.

### A15. People and workers are both first-class

The owner, invited members and workers act through the same primitives. Roles and groups
decide each one's reach, and every handoff between them (a message, a routed request, a card)
is tracked to the result.

### A16. A human joins the loop for judgment, with everything in view

A worker brings the owner only the decisions that are the owner's to make, and the owner sees
the full context when they do: the thread, the evidence, the screenshots. Automation on the owner's machine runs off
the owner's screen and logs every step, so a person can watch, review or take over at any
point.

### A17. Every task is verified, at a named level

A claim of done carries the evidence for it and names how far it got: inspected, tested,
verified end to end, deployed, or verified live. A result nobody checked is reported as
unchecked.

## How a change keeps this

Every change names the invariants it serves in its commit body (`Vision: A12, A17`). Each
invariant is held by the checks below where one exists; a row with none is the next check to
write (A14).

| Invariant | Held by today |
|---|---|
| A1, A8 | the land review (`REVIEW.md`); `tests/dashboard_assets.rs` for names the dashboard defines twice |
| A3 | `[owner]` paths in `scripts/review-tiers.txt`; owner-only routes; the approval holds |
| A4, A17 | the board refuses done without evidence; deploy-wake asks the author to check prod |
| A5 | `crates/amux-server/tests/diagnostic_contract.rs` |
| A6 | the pre-commit fork refusal; the pre-push land receipt; the builder deploys only green main |
| A10 | `scripts/check_rules_tree.py` |
| A12 | `boundaries.toml` and its guard (email, payments, credentials); the outbound and email holds |
| A13 | the server's origin stamp on sends; commit trailers written by the hooks |
| A2, A7, A9, A11, A14, A15, A16 | none yet: held by the after-land vision review alone |

`amux land` refuses a commit whose body has no `Vision:` line. After a land, a fresh model
judges each commit against this file (`ci/vision-review/`, `scripts/vision_review.py`) and
sends any violation to the lane that wrote it. That review blocks nothing.

## Where it is going

- **From operator to owner.** Today the owner still drives individual workers. The end state
  is the owner setting goals and amux running the fleet against them.
- **Every loop closed.** Each surface (the product, go-to-market, support, the harness itself)
  runs as a loop that measures its own result and acts on a miss, so the owner reviews outcomes
  rather than steps.
- **Workers that improve the harness.** Workers find their own friction (`frustrations.md`),
  fix it at the root, and get faster and cheaper over time.
- **The same thing for anyone.** Cloud amux gives another founder this without running a Mac.

## Values

The ten rules in `.claude/rules/ethos.md` are the lens every review applies. The incidents
behind them are in `docs/ethos-incidents.md`.
