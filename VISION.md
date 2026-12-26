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

**amux is where people and AI workers do their work together, at any scale.**

It started as one person running a company with AI workers, and that stays the first case. The
goal is multiplayer (owner, 2026-12-25): hundreds, thousands and eventually millions of agents
working with people, across teams and companies, on shared state that every one of them can see,
trust and build on. People set direction and make the calls only they can make. Workers do the
rest. amux shows each person what every worker is doing, carries their intent to them, and holds
them to their rules, from a desk or a phone.

**Every artifact is usable anywhere** (owner, 2026-12-25). A table, a document, a sheet, a
video project, an app, an API or a CRM list is made once and opened by any app, worker or API
that holds a grant to it, with its permissions, attribution, lineage, version history and forks
attached. One store serves both the flexible apps people build for themselves and the
opinionated apps amux offers (Craft, the CRM), so a person on one and a teammate on the other
share the same state, and either can open, change or fork what the other uses. The customer owns
the outcome because they can see and change how it works. The aim is a fluid application
experience for every knowledge worker, whatever app they use, that learns and improves as they
use it. Design: `docs/design/platform.md`. Build order, scores and what gets replaced:
`docs/design/platform-plan.md`.

**Five journeys prove it.** Each works from start to finish, for two people and their workers at
once, or the goal is not met. None does yet (`docs/audits/2026-12-26-platform-audit.md`).

1. Open a CRM list in the spreadsheet app, edit it, and the CRM has the change.
2. Use a spreadsheet as the database behind an app and its API.
3. Two apps read and write one table, each person seeing only what they may.
4. Fork an app, Excel included, make it your own, and keep working on the same data.
5. One app calls another app's API, as the person using it.

One recorded story, the lifecycle test in `docs/design/platform-plan.md`, runs all five in order and
adds an attack, a bad release, a lost server and an improvement learned from use. Its score is the
steps that pass.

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
  to the commit that finished it (`amux requests`) (A15). **Direction:** identity across
  workspaces, artifacts shared across them by grant, and workers and live rooms that run on
  more than one machine (A21).
- **Apps on shared artifacts.** Page apps with a worker backend and their own APIs, sixteen
  Craft apps that open amux files, live Yjs rooms, and analytics for the owner's sites.
  **Direction:** an app's tables become artifacts other apps, Grid and the CRM open by grant;
  Craft apps bind to tables and join rooms; a fork configures an app and keeps its data (A18 to
  A20). Users' apps, local repos and connected outside sites get amux's own pipeline and
  analytics (A22).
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

amux is built from workers, board, messages, schedules, artifacts, groups, memories and
environment. A new feature is configuration of these plus the surface that shows it. A request
that seems to need a ninth primitive means the design is wrong. Artifacts are what files grew
into (owner, 2026-12-25): a file, a table, a document, an app or an API, each with one
permanent id (A18). An app, a dashboard or a Craft editor is a view over artifacts, never a new primitive.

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

### A3. A person's attention is the scarce resource

The owner of a workspace, and each person who owns an artifact in it, decides what is theirs;
amux spends their attention only on that. For the workspace owner that is money, anyone outside the company,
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
change. When the paradigm itself is wrong, replace it for everyone (A23).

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

### A18. Every artifact has one id and is usable anywhere

Anything a person or worker makes has one permanent, opaque id that names it in the store where
it already lives. A path such as `table:acme/repairs.jobs` is an alias that resolves to it, so a
rename or move never breaks a grant, a lineage link or a ledger row. Any surface (an app, a Craft editor, a worker, the CLI, an API
caller) reads and writes it by that id. A feature that hides its data where no other surface can
open it, or copies data from one artifact into another to share it, is a defect: share by grant,
copy only by fork. A sheet can serve as a table and a table can open as a sheet: the format a person
prefers never decides who else can use the data.

Usable anywhere means by whoever holds a grant. Secrets, health, location, journal, clipboard,
email bodies, private messages, call transcripts and browser traces are closed by default: an item
opens only by its own grant, never as a collection, and a vault value is used through a proxy and
never read.

### A19. An artifact carries its grants, attribution, lineage, versions and forks

Who may read, write, fork, share, run or call an artifact is a grant, decided by one function
for every surface (A14), for the whole chain acting: (person, worker, app), with the effective
right the intersection of all of them. Every change names its actor (A13). Its lineage names what it was made
from, the request behind it and the parent it was forked from. Every write keeps the earlier
version (`docs/design/universal-versioning.md`). A fork is a new artifact with its own owner and
a link to its parent. An approval covers what was approved: a change that widens access after it
waits for a new one. Access state lives apart from data, so restoring an old version never brings
back a revoked right.

### A20. Flexible and opinionated apps share one state

The apps people build for themselves and the apps amux ships read the same artifacts. A person
configures an app by forking it. There are two forks, and a surface says which it is making: a
**view fork** copies the app and stays on the same live data under the same grants, and is the
default; a **data fork** also copies the rows its maker may see. (Changes to amux itself still take
no forks, A6.) Every opinionated app shows its tables, queries and worker contract to whoever holds
the grant, so a customer can understand, change and own what they run. Usage of the flexible apps
is the record that proposes the next opinionated one.

### A21. Built for a million principals

No design assumes one owner, one machine, one terminal server or one database file. A person has one
identity across workspaces; a workspace is the unit of data and policy; an artifact crosses
workspaces only by grant. A person's proven identity survives every hop, the cloud gateway included,
and a name nobody proved is recorded as claimed. Truth never lives only in one process's memory. A
change wakes only those watching the thing that changed, and a database the server opens is a
database it backs up. Each new table, log or index states how it stays coherent at 100 times
today's volume (ethos rule 5).

### A22. Users' apps are secure, and get amux's own pipeline

An app's code holds no ambient authority. It runs outside the server, on its own origin or in a
box with its own uid, and every call is decided for the pair (person, app): the intersection of
the app's grant and the person's rights, denied by default. Apps never send SQL to a shared
store; row policy is a predicate the server builds. Secrets never reach app code. Content from an
app is hostile wherever amux renders it or a worker reads it. Every app has a kill switch, and
going public is the owner's decision. A user's app, local repo or connected outside site gets the paradigm amux uses for
itself (A8): a gate before live, deploy, a check that it works live, rollback, and analytics on
by default. A security change to this model is reviewed by a security lane before it ships.

### A23. The current system is not permanent

These invariants and people's data last. The code, the stores, the formats and the libraries
do not (owner, 2026-12-26: "don't take the current system as the permanent"). A design starts
from what the goal needs, and what exists stays where it wins on the same test. A replacement
starts when the old shape blocks a test or a score, or leaves two ways to do one thing (A8);
tidying alone does not qualify. It runs beside the old path, takes over in steps that can be
undone, and is finished when the old path is deleted. Moving people's live data waits for the
owner. amux's own features (the board, the CRM, files, Craft) move onto the platform users get,
with no private door.

### A24. One shared part per job, so an improvement reaches everything

The worker is the unit of intelligence (owner, 2026-12-26: "as workers improve everything that
integrates them should also improve"). A feature that needs judgment asks a worker. It carries no
model, prompt or memory of its own. The same holds for the other parts: artifacts hold state,
`authorize` decides access, the pipeline ships change, analytics measures it, and Craft edits.
Each is built once and used by reference, never copied, so work on one part pays out everywhere.

- What a worker knows and can do is kept apart from a running copy of it. That definition is an
  artifact, with an id, versions, grants, lineage and forks (A18, A19).
- A better worker reaches its users as a release does: its users' own tests, a gradual start, a
  way back (A22). A mistake spreads by the same route as an improvement.
- A worker's skill travels. Its rights and what it saw do not: each use has the rights of that
  person, worker and app together. What it learned stays behind the grant it was learned under, and
  nothing learned from one customer reaches another.
- What can be computed is computed. A worker is for judgment (A2).
- **Meta calls are the exception** (owner, 2026-12-26), such as Lookup on highlighted text: one quick
  question and answer that helps a person use amux, with no tools, no memory and no action taken.
  They share one helper call and one model setting, so they improve together too.

### A25. Every stage of work is an event

Any work is a pipeline: a release, a month-end close, a contract, a hire (owner, 2026-12-26: "anything can be
part of a pipeline"). The worker sets out its stages first, from the task or a template, any number of them, each
with a way to tell that it is done, and is told as each one happens so it can drive the work to the end. Each
change of stage is one event, written once by the part that did it: a worker's hook, git, the gate, a runner,
the builder, email, a file, a signature, Analytics. It says when it happened, whose work it is, which request it serves and, when the work
waits, what it waits for. A worker's status, its card, Pipelines and every wake read those events. None of
them works out a stage of its own from logs, timers or terminal text.

A hook reports what a worker did; only the stage's own runner says that it passed. A stage nobody reported
reads "not reported". An event starts a model turn only when there is something to decide (A2).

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
| A24 | none yet; the plan has CI count model calls that are neither a worker's nor a listed meta call, and the count may only fall |
| A23 | none yet; the plan's scorecards are to count old paths still present |
| A25 | none yet; `docs/design/pipeline-placement.md` step 1 compares events with processes, git and GitHub each minute |
| A18, A19, A20, A21, A22 | none yet; the five journeys are the acceptance tests to write first. Page apps refuse `ATTACH` (`api/pages.rs`) and keep refusing it: tables are shared through the decision function A19 names |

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
- **From one owner to multiplayer.** Teams, then companies, then networks of them, working with
  agents on artifacts they share by grant, with one identity per person (A21).
- **Every app composable.** Whatever app a knowledge worker uses, it reads and writes the same
  artifacts, so work moves between apps and people without export, and each app improves from how
  it is used (A18 to A20).
- **Reusable, parameterized UI components.** Modals, buttons, search bars, worker inputs, chat
  inputs: each is one component used everywhere, configured by its context. A search bar in
  Schedules and a search bar on the home page share the same rendering, the same chip pattern and
  the same keyboard behavior; only the filters differ. Consistency compounds: every new surface
  gets better inputs for free, and a fix to the component reaches every place at once.

## Values

The ten rules in `.claude/rules/ethos.md` are the lens every review applies. The incidents
behind them are in `docs/ethos-incidents.md`.
