# amux as a factory for knowledge workers: a UX assessment and proposal

Owner, 2026-12-16: amux is reaching people beyond developers. The goal is a
factory for knowledge workers, technical and non-technical, where anyone can
build their own factory out of the primitives amux already co-locates. The
problem is that the UX is overwhelming. This doc assesses the current UX with
evidence, looks at how other products handle the same tension, works the
problem from first principles, and proposes a direction, including whether to
let people make their own skins.

Status: proposal for the owner's review. Nothing here is built.

## 1. What I measured

From the live dashboard (982ef22e7), desktop 1440x900 and phone 390x844,
on the owner's own amux (15 workers). Screenshots in the session scratch;
counts from the DOM and from `index.html`.

| Surface | What a person faces |
|---|---|
| Top level | About 40 views reachable from the main nav: Intent, Workers, Board, CRM, Outbound, Social, Usage, Tasks, Groups, Calendar, Scheduler, Files, Scratchpad, Record, Models, Bluetooth, Dictation, MDAI, Draw, Torrents, SQL, Vault, Policies, Boxes, Craft, Photos, Calls, Email, Messages, Metrics, Logs, Map, Disk, Browser, Skills, Hotkeys, Cost, Connectors, Artifacts, Pages |
| Home (Workers) | 226 visible buttons, about 100 badges or pills, before any click |
| Board | About 350 visible buttons |
| One worker | 26 tabs (Terminal, Steering, Chat, Messages, Schedules, Configurations, Board, Commits, Tasks, Memory, Translate, Dictation, Read alouds, Cost, Transcript, Worktree, Logs, Shell, Converse, Files, Outbound, Artifacts, Apps, Intent, Computer), about 800 buttons on desktop |
| Settings | 6 tabs and about 61 sections in the Settings modal, and that is one of about ten places a setting lives (section 4.8) |
| Code | app.js is 92,000 lines; index.html 4,800 |

What the first screen says, read as a newcomer:

- **Alarms before anything else.** A red banner (10 emails held), a bell at
  99+, a red "8 limited · reset 07:00" and an orange "22 need input". All are
  true. None says what to do first, and together they read as "something is
  wrong".
- **Developer vocabulary on every card.** YOLO, INFERRED, CARDLESS TURN,
  ISOLATED, BACKGROUND JOB, a git branch, a file path, a model id, and a
  ledger line like "12 asks open · 2/2 sched · 1 doing". For a non-developer
  each one is a question.
- **The worker's own terminal is the main view of a worker.** For a developer
  it is the truth. For a recruiter it is a wall of tool calls.
- **Nav mirrors the implementation.** There is a view per feature, per
  integration and per primitive (Groups, Scheduler, Policies, Vault, Models,
  Bluetooth, Torrents). Each was added for a good reason, one at a time, and
  nothing ever left. That is how a power tool grows, and it is why it feels
  like a cockpit.

What already works and should be kept: one place where everything lives
(files, workers, board, schedules, memory, apps all co-located), the Intent
view as a place to say what you want, Apps as a way to give a job its own
interface, the phone rule of one row of controls, and the approval gates.

## 2. The problem, stated from first principles

A knowledge worker does not want workers, cards, schedules or connectors.
They want an outcome that keeps happening: "screen every applicant the same
day", "a weekly competitor brief", "invoices reconciled every Friday". amux's
primitives (board, workers, schedulers, filesystem, groups, memories,
environment, messages) are exactly what such an outcome is made of. The
mismatch is that the UI shows the parts, and asks the person to assemble the
machine in their head.

So the real question is what unit a person works with. Three observations
follow:

1. **The unit is a factory, an outcome that runs.** A factory is a bundle of
   primitives with a purpose: a few workers, their schedules, a board lane,
   a folder, the connectors they use, the memory they keep, and a page that
   shows its output. amux already has every part; it has no name for the
   whole.
2. **There are three kinds of people, and they need different surfaces over
   the same factory.** A *user* consumes a factory's output and answers its
   questions. A *builder* makes and changes factories. An *operator* (today's
   owner, a developer) sees and tunes the machinery. Airtable's numbers make
   the point: fewer than 20% of employees in an Airtable customer worked in
   the builder; the rest used an interface someone made for their role.
3. **Attention is the scarce resource.** The first
   screen spends the person's attention on alarms and ledgers. A factory for
   non-technical people needs one honest answer to "what needs me now", and
   everything else quiet until asked.

## 3. How others handle it

- **Athena Intelligence** (the app on the owner's Mac): a handful of modules
  (Chat, Reports, Drive, Sheets, Notebooks, Spaces, Flows), with the agent as
  the front door and an explicit switch between co-pilot and autonomous. The
  machinery (models, runs, logs) sits one level behind the work.
  Its Mac app's home (seen 2026-12-16 through `amux computer mac`, granted on
  the owner's own message): one question in the middle, "What should we work
  on?", one composer with a Tools count, a model picker and a voice button; a
  left rail with two tabs, Chats and Files, and a session list; search on
  Cmd-K; Apps at the bottom corner. No status ledgers, no developer terms,
  no alarms. Everything else is behind search and Apps.
- **Airtable Interfaces**: builders work in the base; everyone else gets an
  interface made for their role. Onboarding shows a role-aware gallery of app
  ideas before the builder opens, with sample data so nothing starts blank.
- **Slack and Linear**: each person chooses which nav items show; the rest
  live under More. Linear splits settings into Account, Features,
  Administration (admins only) and Teams, so most people never see admin.
- **VS Code profiles** (and Obsidian workspaces): a named bundle of layout,
  settings and extensions you switch between per role. This is the closest
  existing model for "skins" that change what the product shows as well as
  its colors.
- **Template-first agent builders** (Zapier, Lindy, Taskade, MindStudio):
  start from "what do you want done" or a gallery, and generate the machine.
  The common critique is that most agent platforms still assume a developer.

The pattern across all of them: one front door, the work in the middle, the
machinery one level down, and the nav shaped by who you are.

## 4. Proposal

### 4.1 Name the factory, and make it the home screen

Add one concept, **Factory**, as a named group of primitives with a purpose
and a page. It needs no new primitive: a factory is a **group** (workers,
schedules, connectors, memory and folder already scope to groups) plus an
**App page** as its face (the Apps work just landed: notes, annotate, live
collaboration). Ethos: this re-expresses existing primitives, so it is
configuration and UX.

The home screen for a non-technical person becomes their factories, each a
card with what it produced, what it needs from them, and whether it is
running. "Workers" becomes the operator's view of the same thing.

### 4.2 One front door: say what you want

The Intent view already takes "keep amux builds through Apple review" and
turns it into work. Make it the front door for everyone: "Build me a factory
that screens applicants from the careers inbox every morning" creates the
group, the workers, the schedule, the page, and asks for the connectors it
needs, through the same approval gates. Building by describing is how a
non-technical person self-serves; the gallery (4.4) is how they discover
what to ask for.

Intent creates a worker for a request only when no existing worker fits, and
until now that worker stayed forever: one worker per request, piling up.
Workers Intent creates now carry AMUX_RETIRE_WHEN_DONE=1, and board-drive
archives one (reversible, with its log, cards and files kept) once it has no
open card, no enabled schedule, is not mid-turn, and has been quiet (no
message, wake, start or turn) for AMUX_RETIRE_IDLE_HOURS (unset or 0: never, the default). Inside a factory, Intent should route to
the factory's own workers first, so a new worker is the exception.

### 4.3 Three levels over one product: Use, Build, Operate

One switch, per person, that decides how much machinery shows:

| Level | Nav | A worker shows | Cards say |
|---|---|---|---|
| Use | Home (factories), Needs you, Files, Ask | Its output and its questions | "Screening 14 applicants · 2 need you" |
| Build | + Factories, Apps, Schedules, Connectors | + Chat, Steering, Memory, Schedules | + what it is doing in plain words |
| Operate (today) | everything | all 26 tabs | today's ledger, model, branch |

Nothing is removed; a level hides what that person does not need, and every
hidden view stays reachable by search (Cmd-K) and by "Show all". Members and
invited people default to Use; the owner to Operate. This is Linear's split
and Slack's "More", applied to a factory.

### 4.4 A gallery of factories, starting with five from real use

The first five come from the five most recent and substantial use cases on
sandbox.amux.io (read 2026-12-16; 33 workers, by last activity and cards):

| Factory | From | What it does |
|---|---|---|
| **Compliance desk** | a skilled-nursing use case (Dec 15) | Survey plan-of-correction drafts, staffing (PBJ) checks, policy vs CMS review, infection and antibiotic reports, in-service training translated |
| **Property operations desk** | a property management customer: two workers and a page (Dec 11-14, 17 cards) | Building violations and work orders rebuilt nightly against an answer key, a weekly exception report, per-super daily call sheets and photo intake |
| **Prospecting engine** | the go-to-market workers and a healthcare recruiting customer's pilot (Dec 14, 12 cards) | Ideal customer profile, lookalike companies, decision-makers, a record per lead, outreach sequences drafted for approval |
| **Bid and feasibility studio** | a construction and commercial property use case (Nov 19) | Programming and feasibility, code and zoning review, tenant-improvement scopes, cost estimates, bid and submittal support |
| **Close and reconciliation** | an accounting customer's workers (Nov 13, 18 cards) | Weekly AR reconciliation: payments matched to closed invoices, exceptions explained in the client's voice, a summary that balances to zero |

All five share one anatomy, which is what a factory template should encode:

1. **Sources**: a system of record read through a connector or a drop folder
   (a city violations database, an ERP, federal rules, a CRM, plan sets).
   Read-only by default.
2. **A rhythm**: a schedule that rebuilds the output (nightly, weekly, at
   month end).
3. **Checks**: the rebuild is checked against something known (an answer
   key, a zero balance, a regulation), so a wrong result is visible.
4. **Exceptions to a person**: what the checks cannot settle becomes a short
   list of items for a human, the factory's Needs you.
5. **A face**: a page that shows the output, and drafts held for approval
   for anything that leaves the company.

The same sandbox shows the Intent bloat in 4.2 plainly: one request ("spin up
5 sales related workers") left about thirteen sales and marketing workers
that never ran past their first turn, beside two more workers named after
requests. A factory template made with Intent would create the
factory's few workers once, and route later requests to them.

Each factory in the gallery is a manifest (4.5) that creates its group,
workers, schedules and page, with sample data so the page is never blank,
and the owner's own factories can be published to it.

### 4.5 Skins: yes, as data, in three layers

Letting people make their own skins is right, provided a skin is **data the
product reads**: a file of settings and labels, with the product's own code
doing the drawing. Three layers, from shallow to deep:

1. **Theme**: colors, type, density. Exists today (themes, brand tokens).
   User-made themes are a JSON of token values; safe and cheap.
2. **Workspace**: which views show and in what order, what they are called
   (a recruiter's "Candidates" for Board), what the home page shows, which
   worker tabs exist, and the level (4.3). A JSON manifest, per person or per
   group, switchable like a VS Code profile.
3. **Factory face**: the page a factory shows, built with Apps (HTML the
   worker writes, served on the apps origin with its own approval). This is
   where real customization lives, and it is already sandboxed.

How it works: a skin is a file in the person's amux (`~/.amux/skins/<name>.json`
for layers 1 and 2, an App for layer 3), so it is versioned, shareable as a
file, and a worker can write one ("make me a workspace for a recruiter").
Guardrails that no skin can change: Needs you and approvals always show,
the owner's gates (money, outside sends, boundaries) always apply, and a
member's skin cannot widen their scope.

### 4.6 An attention budget

One "Needs you" with a count, ordered by what is blocking a factory, and
nothing else red on the first screen. Rate limits, held emails, background
failures fold into it as items with a plain sentence and one action, or move
to the operator's view. The 99+ bell becomes the same list.

### 4.7 Plain words by default

A glossary pass on everything a Use-level person sees: no YOLO, INFERRED,
CARDLESS, ISOLATED, branch or path. "Working on: screening Jane Doe" in
place of "Verifying worker token fix deployment · board 1d". The developer
vocabulary stays in Operate.

### 4.8 Settings: one place, asked the way people think

**What is there today.** A setting can live in about ten places:

| Where | What |
|---|---|
| Settings (gear) | 6 tabs (Account, Workers, Notifications, Integrations, Mac, Device), about 61 sections |
| Scope tab | raw env keys at worker, group and global layers, typed by name |
| A worker's Configurations tab | that worker's model, flags, directory, groups |
| Groups | group-level defaults |
| Views that are settings | Connectors, Vault, Policies, Models, Hotkeys, Skills, usage limits |
| `~/.amux/server.env` | server keys, applied on restart (58 set on the owner's machine) |
| `~/.amux/*.toml` and `*.json` | about 52 files (boundaries, browser methods, schedules briefs, ...) |
| The Mac app's Settings window | native controls for computer use, hotkeys, updates |
| The iPhone app | its own settings |
| This browser | per-device preferences |

Underneath, the server reads about 855 distinct `AMUX_*` keys and 53 `CC_*`
keys. Most are tuning knobs that exist for good reasons, but nothing tells a
person which few matter, and the same setting can be set in two places that
disagree.

**Proposal.**

1. **One Settings, five questions.** Organize by what a person is trying to
   decide:
   - *You*: account, notifications, devices, appearance and skin.
   - *This factory* (or this worker): what it may use (connectors, folders,
     apps, budget) and how it behaves (model, schedule, approvals).
   - *Everyone*: defaults for all factories and workers.
   - *Safety*: approvals, spending, outside sends, boundaries. Read-only for
     anyone but the owner.
   - *Advanced*: every key, searchable, for Operate level only.
2. **Each setting shows once, with where it applies.** A setting has one row
   and a scope control (me, this worker, this group, everyone), showing the
   value in effect and where it comes from. amux already computes this
   (`/api/sessions/<w>/env-explain`); the UI should show it instead of four
   tabs that each hold part of it.
3. **A registry of user-facing settings.** Of the ~900 keys, perhaps 40 are
   things a person should ever change. Each gets a plain name, a sentence, a
   default and a level (Use, Build, Operate). Everything else stays a key,
   reachable from Advanced search. The registry is data, so a skin (4.5) can
   relabel or hide rows, and a worker can answer "what does this do".
4. **No settings that need a file or a restart.** server.env keys and the
   toml files become rows in the same Settings (the server already writes
   server.env through `settings::set_server_env_key`); the native Mac and
   iPhone screens show the same page, as the Mac app's Settings window
   already does for the web settings.
5. **Ask instead of hunting.** "Make Lisa's factory stop emailing after 6pm"
   goes through Intent, which finds the setting and changes it within the
   person's level, with the change shown and reversible.

## 5. How we will know it worked

- **Time to first value** for a non-technical person: from sign-in to a
  factory producing something they wanted. Target under 10 minutes with the
  gallery, measured on new members.
- **First-screen load**: visible controls on the Use-level home, from 226 to
  under 30; red elements on a calm day, to 0.
- **Self-service**: share of factories created by describing or from the
  gallery, against created by hand.
- **Escape rate**: how often a Use-level person opens "Show all", which says
  what the level is missing.
- **Settings**: places a setting can be changed, from about ten to one; a
  person finds a setting by search or by asking in under 30 seconds.
- **Worker count**: workers per request through Intent, and how many sit
  idle with no open work (the retirement above should hold this near zero).

### The eval: the five factories' real jobs, end to end

Owner, 2026-12-16: the top sandbox use cases are the test set, and every UX
change is checked by running them end to end and showing they got simpler.
`scripts/factory-eval.mjs` does it, read-only. Each job (one per factory in
4.4) is what a person comes for: the latest plan-of-correction draft, today's
call sheet and exceptions, this week's leads and the drafts waiting, a
project's cost estimate, this week's reconciliation and its exceptions. The
customer-specific mapping (worker, folder) lives in a private
`~/.amux/factory-evals.json`, never in this public repo.

It walks today's route from home to the result and measures every screen:
clicks, cards to scan to find the right worker, visible controls, developer
terms on the way, and whether one place shows the result with what needs the
person. Baseline, 2026-12-16, on sandbox.amux.io (33 workers):

| Factory | Clicks | Cards to scan | Controls on the route | Developer terms | One place |
|---|---|---|---|---|---|
| Compliance desk | 4 | 0 | 675 | 299 | no |
| Property operations desk | 4 | 5 | 642 | 30 | no |
| Prospecting engine | 4 | 14 | 669 | 12 | no |
| Bid and feasibility studio | 4 | 12 | 611 | 17 | no |
| Close and reconciliation | 4 | 13 | 695 | 101 | no |
| **Total** | **20** | **44** | **3,292** | **459** | **0 of 5** |

The targets the factory page (4.1) has to hit on the same five jobs: one click
from home to each result, no cards to scan, under 30 controls on the factory
page, no developer terms at Use level, and one place for all five.
`--baseline` prints the change against a saved run.

## 6. Order of work

1. Levels and the workspace manifest (4.3, 4.5 layer 2), with Use as the
   default for members. Mostly hiding and relabeling existing views; small,
   reversible, and immediately calmer.
2. Needs you as the one attention surface (4.6) and the plain-words pass (4.7).
3. Factory as a named group with an App face, and the factory home (4.1).
4. Describe-to-build through Intent (4.2), then the gallery (4.4).
5. User-made themes and workspaces as files, and publishing factories to the gallery.

## 6b. Walkthrough on a fresh server (2026-12-16)

A new amux server (its own data folder, port and tmux, the dashboard from
this branch) was walked as a new, non-technical person would, with a screenshot
per step, starting the Close and reconciliation factory from two CSV exports.

What worked end to end: the factory was made with its folder, one lead worker
in the factory's group (the group lists it) and a weekly schedule with its
wake check. From two files the worker wrote a reconciliation table and a
summary that found the one real exception (an invoice closed 100.00 short),
explained two others, and filed one plain question that showed on the
factory's page above its results. Home showed "1 needs you · Latest:
reconciliation-nov.csv"; one click opened the page; one more opened the
result as a table.

What was wrong, and is fixed in the same change:

| Found | Fix |
|---|---|
| The first screen showed only Intent and More; Factories was not there and More did not describe it | A new person starts with Factories; More lists it first; Intent's empty screen offers "Start a factory" |
| Giving a factory its files meant the developer file browser (a ~/ path, .amux chips, no upload) | "What it reads" on the factory page: its files and Add files |
| Starting one ended on "Start: done" | "<name> is set up" |
| A name already used by a worker failed half way and left a folder | Names avoid existing workers; a failed create removes what it made |
| A factory could not take a worker it did not create, or show its schedules | Settings: who works on it (its group) with Add a worker and ×, and when it runs |
| The first visit's folder check answered 404 and filed a bug card | It looks in the parent folder first |
| Workers on a server whose home differs from the person's could not sign in to Claude (the login is in the Mac keychain, tied to the config folder) | Operational: a server for a person runs in their home |

Still open:

- **A new server's board fills with system cards** (about fifteen in
  minutes: failing invariants, CI runs, unhealthy jobs). A non-technical
  person reads them as their own to-dos. They belong to whoever operates the
  server, not on the person's board.
- Results are listed newest first; when a run writes a table and a summary
  at once, the summary should lead.

## 7. Decisions for the owner

1. **The name.** Decided (2026-12-16): Factory.
2. **Default level** for invited members: Use (recommended), or Build?
3. **Skins**: allow person-made workspace skins now (recommended, as data),
   and defer person-made factory faces to Apps, which already exist?
4. **The gallery's first five factories**: drawn from sandbox.amux.io (4.4).
   Confirm the five and their names.

## Sources

- [Athena Intelligence](https://athenaintel.com/) and [its Claude case study](https://claude.com/customers/athena)
- [Airtable's interface builder launch](https://blog.airtable.com/interfacebuilder/) and [Airtable's end-user adoption gap (Sacra)](https://sacra.com/chat/h/800e508b-9c30-4c29-a6d4-fec01fbeedaf/)
- [Airtable onboarding teardown (Candu)](https://www.candu.ai/blog/airtable-vibecoding-onboarding)
- [Linear's personalized sidebar](https://linear.app/changelog/2024-12-18-personalized-sidebar) and [Slack's sidebar preferences](https://slack.com/help/articles/212596808-Adjust-your-sidebar-preferences)
- [Progressive disclosure in AI interfaces (Uxcel)](https://app.uxcel.com/courses/ai-fundamentals-for-ux/human-centered-ai-principles-052/progressive-disclosure-in-ai-interfaces-2103) and [AI agent platforms for non-technical users (MindStudio)](https://mindstudio.ai/blog/best-ai-agent-platforms-non-technical)

## Workers first (owner, 2026-12-17)

"I don't like the factory view, I feel like the move is to just teach: create a
worker for each employee you have and prompt that worker to do everything. Let's
keep factory and intent hidden in tab view."

- A new person's bar is Workers and More. Intent and Factories join only when
  someone adds them; a layout someone saved is never changed.
- With every tab shown, Intent and Factories start hidden for someone with no
  saved layout.
- The Results and Builder views center on Workers: Results is Workers, Board and
  Files; Builder adds Apps, Scheduler and Messages. The YAML `level:` names match.
- A task opens in its simple form on any short bar.
- Factories and Intent still work for anyone who adds them.

## A factory is not a group (owner, 2026-12-17)

"You made a group for every worker." A factory used to tag its lead worker with a
group of its own, so every factory added a one-worker group to the Groups tab. Its
workers are now the ones its record names (`factory.json` `workers`); making a
factory or adding a worker to one leaves groups alone. Groups stay what a person
makes them.

## The line: what makes it a factory (owner, 2026-12-17)

"Factory needs to fully showcase the goal that we have factory for knowledge
work." Home leads with the outcomes a person has, what needs them first, and
each shows the anatomy from 4.4 as five steps: Reads, Does the work, Checks it,
Asks you, Delivers. Every step opens the real part (the folder, the parts list,
the question, the newest result). The same line sits under a factory's name. On
a phone it runs down the card, and under Details on the factory's page. `checks`
is a factory's own words for how its result is checked: each template has one,
and the YAML takes one (`checks: 22 counts must tie to your answer key`).

## Three layers, one page (owner, 2026-12-16)

A factory is an outcome. amux makes the workers, apps, folders, schedules and
tasks behind it, and each person decides how much of that to see:

| Layer | For | Opens on | Shows |
|---|---|---|---|
| Results | Someone who wants the outcome | Factories, no tab bar | Ask, results, what needs them |
| Builder | Someone who tweaks the parts | Factories | The same, with "What's inside" open, plus Apps, Files, Board, Scheduler, Workers and Messages |
| Everything | Whoever runs it | Their last tab | Every tab, and the setup as YAML |

- A layer is a view, not a permission. Member scope is what limits reach.
- It is kept per signed-in person (`api/prefs.rs` `PERSONAL`), so two people on
  one server do not overwrite each other.
- "What's inside" never copies a part. Each row opens the app, folder, worker,
  schedule, task or log where it already lives. Opened from a chosen layer, its
  tab shows while it is open and does not join the bar.
- The same thing as YAML: `view: {level, people, home, tabs, theme, dark_mode,
  name, tagline, color}`, `resources`, and `factories`, including one over
  workers and apps that already exist (`workers`, `apps`, `results`, `reads`).
  `GET /api/env/export` writes it, `POST /api/env/apply?dry_run=1` checks it.
