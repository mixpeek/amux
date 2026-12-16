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
| Settings | 6 tabs, about 61 sections |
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
  Screenshots of the app itself are pending the owner's approval of computer
  use for Athena.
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

### 4.4 A gallery of factories, by role

A gallery the first screen offers when there is nothing yet: Recruiting,
Sales prospecting, Research brief, Finance close, Support triage, Content
calendar, and the developer ones that exist today. Each is a manifest (4.5)
that creates its group, workers, schedules and page, with sample data so the
page is never blank. The owner's own factories can be published to it.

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

## 6. Order of work

1. Levels and the workspace manifest (4.3, 4.5 layer 2), with Use as the
   default for members. Mostly hiding and relabeling existing views; small,
   reversible, and immediately calmer.
2. Needs you as the one attention surface (4.6) and the plain-words pass (4.7).
3. Factory as a named group with an App face, and the factory home (4.1).
4. Describe-to-build through Intent (4.2), then the gallery (4.4).
5. User-made themes and workspaces as files, and publishing factories to the gallery.

## 7. Decisions for the owner

1. **The name.** "Factory" for the bundle, or something softer for
   non-technical people ("Team", "Workflow", "Desk")?
2. **Default level** for invited members: Use (recommended), or Build?
3. **Skins**: allow person-made workspace skins now (recommended, as data),
   and defer person-made factory faces to Apps, which already exist?
4. **The gallery's first five factories**: which roles amux sells to first.

## Sources

- [Athena Intelligence](https://athenaintel.com/) and [its Claude case study](https://claude.com/customers/athena)
- [Airtable's interface builder launch](https://blog.airtable.com/interfacebuilder/) and [Airtable's end-user adoption gap (Sacra)](https://sacra.com/chat/h/800e508b-9c30-4c29-a6d4-fec01fbeedaf/)
- [Airtable onboarding teardown (Candu)](https://www.candu.ai/blog/airtable-vibecoding-onboarding)
- [Linear's personalized sidebar](https://linear.app/changelog/2024-12-18-personalized-sidebar) and [Slack's sidebar preferences](https://slack.com/help/articles/212596808-Adjust-your-sidebar-preferences)
- [Progressive disclosure in AI interfaces (Uxcel)](https://app.uxcel.com/courses/ai-fundamentals-for-ux/human-centered-ai-principles-052/progressive-disclosure-in-ai-interfaces-2103) and [AI agent platforms for non-technical users (MindStudio)](https://mindstudio.ai/blog/best-ai-agent-platforms-non-technical)
