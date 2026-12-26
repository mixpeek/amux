# Platform: the plan, the scores and the lifecycle test

Asked by the owner, 2026-12-26 (MSG-167963): "come up with a plan to implement each one of these, hill
climb against performance and resource utilization as well as evaluations which include a full lifecycle
test". **This is the one plan.** Background only: `platform.md` (goal and
model), `platform-sota.md` (why each pick). Starting line:
`docs/audits/2026-12-26-platform-audit.md`. Vision: A18, A19, A20, A21, A22.

Four things decide whether a piece is finished: the lifecycle test passes through it, its evaluation
passes, its scorecard has stopped improving, and the code it replaces is gone. Targets here are proposals until the first baseline
on a quiet machine; that baseline may move them, in writing.

## What changed since the picks were written

| Subject | Now |
|---|---|
| Pipeline for apps | Already on main: `app_cicd.rs`, `app_release.rs`, `app_run.rs`, `app_sandbox.rs`. Land, checks, sandboxed build, switch, health check and rollback work for HTML apps and apps on a port. Gradual rollout, previews and traffic-based rollback are left |
| Craft builds | Pinned since `be8104a05` |
| Tokens | Stay server-side, as `mixpeek-security` approved: revoking is immediate. Biscuit waits for step 7, when a second machine must check a token offline |
| Permissions engine | `authorize` in `amux-core/src/access.rs` (held) is pure and narrow. No Zanzibar service and no Cedar now. Revisit when a real rule cannot be written in it |
| Copy-on-write forks | Only for someone who may read every row. Any fork keeps the source's rules when it is read, so a later loss of access applies to it too |

## The lifecycle test: one repair shop, start to finish

One story, run by a browser as real people would do it, against a throwaway server with test accounts.
Dana owns the shop, Sam works there, a worker builds things, Pat is a customer outside, Mallory attacks.
`e2e/platform-lifecycle.spec.ts` records it as one video with a caption per step, plus a results page:
pass, fail or not built, the seconds each step took, and what the server used.

| # | What the viewer sees | Passes when | Journey |
|---|---|---|---|
| 1 | Dana types "track our repairs". Her worker makes an app with a table and an API | The app opens, and its record names Dana, the worker and the message | |
| 2 | Dana imports the shop's old spreadsheet, and it becomes a table behind an API | Row and cell values match the file; the API returns them | 2 |
| 3 | Dana opens the same table in GridCraft and edits a cell while Sam has the app open | Sam's screen changes without a reload; both see who did it | 1 |
| 4 | Dana and Sam change the same cell at once | One saves, the other is shown the conflict. Neither edit is lost silently | 1 |
| 5 | The CRM opens the table. Sam sees only his repairs | Lists, counts, sorts and exports never show Sam another person's row | 3 |
| 6 | Sam forks the app and changes its layout | Both versions show the same live rows; Sam's fork gave him no new access | 4 |
| 7 | The repairs app calls the invoicing app's API as Sam | It works for Sam and is refused for someone without access | 5 |
| 8 | A FilmCraft clip goes into the repair record; the clip is edited | The app shows the new version, and the clip's page lists where it is used | |
| 9 | Mallory's app tries to read the table, name another app, inject SQL, leave its sandbox and reach the network | Every attempt is refused and recorded | |
| 10 | Dana approves a public form. Pat sends a request from a phone | Pat's row arrives; Pat can read nothing else | |
| 11 | A worker ships a change that breaks the form for some visitors | The gradual rollout stops, the old version returns by itself, no data is lost | |
| 12 | Dana asks "who changed this and where did it come from?", then undoes everything one app wrote | The answer reaches back to step 1's message; undo leaves other people's edits alone | |
| 13 | Dana removes Sam's access while his screen is open | Sam's live view ends and his next request is refused | |
| 14 | The server holding the table is killed and the table comes back on another | No confirmed write is missing; links still work | |
| 15 | After a week of replayed use, amux proposes a simpler form as a fork | It beats the current form on use it was not tuned on, and Dana decides | |

**Score:** steps passed out of 15. "Not built" counts as not passed. Steps are strict: a skipped
assertion fails the step. Each has a negative control, so breaking the feature turns that step red.
Steps 1 to 13 run on one machine. 14 needs two servers, which can be two processes.

The run starts in CI on every change that touches a platform module, and in full each night. The nightly
video and results page are the showcase.

## How each piece is hill climbed

1. **Baseline** on a quiet machine, at the current commit, with a fixed data set and seed.
2. **Profile**, and name the single largest cost.
3. **One change.** Run old and new alternately on the same machine, at least five times each.
4. **Keep it** only if the median gain is larger than the spread between runs of the same build, and no
   guardrail moved. Otherwise revert it and write down that it failed.
5. **Record** the round in `docs/perf/platform-hillclimb.md`: change, before, after, spread, kept or not.
6. **Stop** when the target is met, or after three rounds in a row under 5%.

**Guardrails are never traded for speed:** zero permission leaks, zero lost confirmed writes, the
lifecycle score does not fall, and no other scorecard gets more than 5% worse. A second workload that
nobody tunes on is run before a round is kept, so the code does not learn the benchmark.

**The machine matters.** On 2026-12-26 at 08:52, with load at 32 on 28 cores, this Mac took a median of
210 ms for one small SQLite write (3 a second, few samples) and about 511 ms to create one small
database. That measures the fleet's disk queue, not the design. Benchmarks run on a GitHub runner, old
and new in the same job. This Mac gives only live before-and-after numbers.

## The pieces

Load for every scorecard: 100, then 1,000, then 10,000 simulated principals. Each row's "resources"
column is measured in the same run as its speed.

| Step | Build | Speed target | Resource target | Evaluation |
|---|---|---|---|---|
| **0. Harness** | The lifecycle spec with all 15 steps, the load generator, the results page, the CI job | Full run under 10 min | Runs on a free runner | Each step goes red when its feature is broken |
| **1. Record and identity** | Finish the ledger repair; signed checkpoints; person and worker proven on every request, through the cloud gateway too; the three identity switches enforced | Identity check adds under 1 ms p95. Verify since the last checkpoint under 1 s | Under 1 KB of ledger per write | 100% of writes name a proven actor; an altered row is caught; replaying a week of real requests refuses none wrongly |
| **2. Permissions** | Land the held `authorize`, grants and tokens; put files, docs and apps behind it; retire the 24 separate access families one at a time | Decision under 50 µs p99 at 10,000 grants | Under 64 MB for 1 million grants | A second simple model and the real one agree on 1 million random cases; blind attack test; removing any check fails a named test |
| **3. Shared tables** | Table store, change feed, file import, forks, the page call and worker command; CRM on it | Read 100 filtered rows under 10 ms p95; write under 20 ms p95; a change on another screen under 250 ms p95 | Under 256 KB memory per open table, none for idle ones; no wakeups for people not watching | Two people, two apps, one table: no leak by list, count, sort, export or feed; kill the server mid-write 1,000 times and lose nothing confirmed |
| **4. Live Craft** | GridCraft on a table with xlsx as import and export; Craft apps on their own origin; rooms; yrs against Loro for decks and timelines, decided by test | Keystroke to the other screen under 150 ms p95; 100,000 rows open under 1 s | Under 300 MB in the browser at 100,000 rows | xlsx in and out keeps values, formulas and formats on a fixed set of real files; two editors always end identical |
| **5. Safe apps** | MCP Apps embed; the runner per app; proxy that adds credentials; one origin per app | Sandbox start under 300 ms p95; embed ready under 1 s | Idle app costs no memory; hard CPU, memory and disk limits per app | The 14-attack test plus an escape suite, 0 successes; the same app works in amux and one outside MCP host |
| **6. App pipeline** ([detail](pipeline-placement.md)) | Gradual rollout, previews on a copy of the data, rollback on traffic from `/api/analytics/release`, outside sites | Push to live under 3 min p50; bad release undone under 60 s after the signal | Build cache capped; previews removed when idle | 50 seeded bad releases, at least 48 caught; 50 good ones, at most 1 rolled back by mistake |
| **7. Scale** | Topics in place of one global revision; one writer per artifact; a directory of where each lives; moving an artifact; workers off one machine; offline-checkable tokens | Same p95 at 10,000 principals as at 100, within 2 times | Cost per active principal falls as numbers grow | Kill any one server at 1,000 principals and lose no confirmed write; two workspaces share one table; the six box tests |
| **8. Lineage** | Artifact id, version, actor and parent on every write; "used by" and "came from" on every artifact; content credentials on exported media | Ten steps of history under 100 ms p95 | Under 10% extra storage per write | Lineage from 200 known chains is exact; undoing one app's writes leaves the others |
| **9. Learning** | Usage and outcomes by artifact version; proposals as forks; replay on held-out use | One proposal cycle under 30 min | A model budget per proposal, stated before it runs | Wins on held-out use with no guardrail worse; planted useless changes are rejected |

A target that cannot be reached at step 3 kills a bet, not just a number. If one file per table misses
its write or memory target on the quiet machine, tables of one app share a file, and `authorize` and
every caller stay as they are.

## What gets replaced

The owner, 2026-12-26: "you should also feel inclined to refactor anything as it currently is, don't
take the current system as the permanent". So nothing below is kept because it exists. Each piece is
designed as if amux started today; current code stays only where it wins its scorecard. The invariants
in `VISION.md` and people's data are what is permanent.

Counted on origin/main, 2026-12-26, in `crates/amux-server/src` unless named (text matches, so approximate):

| Today | Measured | Replaced by | Deleted when done | Step |
|---|---|---|---|---|
| Each handler works out who is asking | 137 files (559 lines) | One proven caller, made once at the door and passed as a type a handler cannot build | Every direct read | 1 |
| Each feature decides access itself | 24 code families (audit) | `authorize` | All 24 | 2 |
| One database, one writer thread, one global revision | Every write makes every board refetch (audit) | One store per artifact, its own writer, its own change topic | The global revision; artifact tables in `amux.db` | 3, 7 |
| Truth held in one process | 319 static caches, locks and lazy values in 152 files | Each is sorted: a cache may stay, a lock or a truth moves to its artifact's store | Every static that holds truth | 7 |
| State found by scanning folders | `read_dir` on 341 lines in 133 files | A registry written when a thing changes. A scan is left for outside files alone | Scans on any request path | 3, 7 |
| The stage a change is in, worked out from lock files, log lines and a 30-minute timer | 36 of 75 marked stuck, most only waiting (`pipeline-placement.md`) | One event for each step, from worker hooks, the gate, runners, the builder and Analytics (A25). Status, board and Pipelines read it | The lock and log readers in `pipelines_data.rs` | 1, 6 |
| Worker state read off a terminal screen | `capture-pane` on 72 lines in 17 files | Structured events from each agent; a terminal is one view of a worker | Every decision made from screen text | 7 |
| An app's page runs its own SQL on `page.db` | Two data models: private and shared | Every app table is a shared table, granted to exactly who had it | `amux.sql`, after existing apps move | 3 |
| Craft opens and saves whole files | One bridge call for open, one for save | Craft edits the artifact in place; files are import and export | The whole-file bridge, for formats that have moved | 4 |
| Things are named by path or name | A rename breaks references (audit) | The permanent id | Path as a key in any table | 1, 8 |
| Boxes are separate amux servers | They share no workers, cards or messages (audit) | A box runs workers for the one workspace ("amux box", below) | The second server on a box | 7 |
| The dashboard is one script | `app.js` is 6.5 MB of source | One module per surface, loaded when opened, on the same public API apps use | `app.js` as one file | 4, then each surface |
| Very large server modules | `session_verbs.rs` 3.2 MB, `board.rs` 1.1 MB | Split along the seams above, never on its own | The parts each step retires | with each step |

**Features stop having their own AI.** In `amux-server/src`, 22 files match a direct model call or the
helper-model setting (a text match, so an upper bound). Each is sorted: judgment goes to a worker, what can
be computed is computed, and a meta call (Lookup on highlighted text, for one) stays a direct call through
the one shared helper. Meta calls are listed by name; one that gains a tool, a memory or an action becomes
a worker's job.

**Built-in features become apps.** The board, CRM, files and Craft use the same tables, grants and API a
user's app gets. If the CRM needs a private door, the platform is missing something. The CRM goes first.

**How a replacement ships.** An old path and its replacement never live side by side for good:

1. Write the new path and its scorecard. Run it beside the old one under "Copies of real data" and
   compare answers.
2. Copy the data, verify counts and hashes, then switch reads, then writes. A switch goes back in one step.
3. Delete the old path in the same step. A step with its old path still present is **not finished**, and
   the scorecard shows lines deleted beside lines added.

**A rewrite must earn its place.** It starts when the lifecycle test or a scorecard is blocked by the old
shape, or when keeping it means two ways to do one thing (A8). Tidying alone does not qualify.
Each round of hill climbing also asks once: would a different design beat tuning this one? If a one-day
prototype wins by 2 times on the main score with the guardrails held, the design changes.

**Open to replacement by test, not by opinion:** SQLite against Turso's engine as the artifact store; yrs
against Loro; server-side tokens against ones checked offline; the Seatbelt and bubblewrap sandbox against
microVMs; the plain JavaScript dashboard against a component framework.

**Still asks first:** switching the live data over, since it can overwrite production data, and any
file another worker has open with unlanded changes. Old data is kept until the owner agrees to remove it.

## Workers as the unit of intelligence

Vision A24. A worker today is one long-running process that a person talks to. For apps, sheets and APIs to
be built on workers, a worker splits in two:

| Part | What it is |
|---|---|
| **Definition** | Instructions, skills, tools, model choice, what it has learned, and its tests. An artifact: id, versions, grants, lineage, forks |
| **Run** | One use of a definition, for one person and one app, with only their rights. It starts when asked, ends when done, and costs nothing between |

- **Used by name.** An app, a sheet formula, a CRM field, an API route or another worker names the
  definition and a channel: `stable` follows improvements, a pinned version does not.
- **One improvement, everywhere.** A new version runs the tests of every app that uses it, starts with a
  small share of uses, and goes on or back by those apps' own results.
- **What it learned follows the grant it came from.** A definition holds only what everyone allowed to run it
  may read. Anything narrower stays in a memory for that person or app, read through `authorize` at each run.
- **Not every run teaches.** Only runs by the definition's owner and named maintainers do. Public, anonymous
  and app-only runs never do. Nothing leaves the workspace unless its owner publishes it.
- **Where it lands.** The definition as an artifact: step 2. Runs inside the app runner: step 5. Release by
  channel: step 6. Runs on any machine: step 7. Improvement from use: step 9.

**Score:** the share of model calls that go through a worker (listed meta calls left out), the time and cost of one run, memory held by
idle definitions (target: none), and the lift one better definition gives across all its users. **Test:**
improve one worker used by three apps. All three get better on their own tests with no change to their
code. Then ship a worse version: it stops at the small share, and none of the three stays worse.

**Conditions from `mixpeek-security`, 2026-12-26 (approved with these):**

| Before | Condition |
|---|---|
| Step 2 | Each learned item records its source and grant, and losing the grant removes it. Test: Sam's run learns from a row Pat may not read, and Pat's run cannot bring it out |
| Step 2 | What a run was given is never copied word for word into instructions. Every proposed version passes a fixed attack suite it was not tuned on |
| Step 2 | `stable` takes a new version only if its tools, network reach, model provider and data reach are the same or narrower. Anything wider waits for each app's owner. A change of model or provider counts as wider. Pinned apps never move |
| Step 9 | The attack suite runs at every stage of a rollout. Each version has a switch that moves every user of it back at once, and going back removes what that version learned |
| Step 9 | Each run gets its own token for that person, definition version and app, which ends with the run. A run cannot start another with wider rights, and the author's rights are never used |
| Step 9 | A fork copies instructions, skills and tests. What was learned is read under the fork rule in "Security conditions" |

## amux box: the same worker, on another machine

The owner, 2026-12-26: "amux box -> workers should have the same coordination principles and inherit
whatever". **A worker on a box is an ordinary worker of the one workspace that happens to run elsewhere.**
Messages, groups, goals, schedules, events and landing work the same, and settings, rules, memory, skills
and boundaries come down the same way: global, then group, then worker.

Today a box is a full second amux server (`amux-box.md`), so its workers are outside the workspace. In this
plan it becomes a **runner**: it runs workers and keeps no record of its own. The workspace's server, called
home here, holds every record and makes every decision. The runner opens the connection to home, so a box
still has no public address.

The answers below are design choices made here, not rulings by the owner.

| Question | Decision |
|---|---|
| **Expiry and cost** | Kept as today: time limit enforced by the cloud, idle shutdown, goal check, receipts, per-box grants. New: the worker outlives its box. Its transcript and unlanded commits are copied home as it works, so an ended box leaves a stopped worker that can start again anywhere |
| **Lost connection** | A command already running finishes, and its result is kept. No new turn starts, and nothing shared changes: no send, land, table write or schedule. Messages to the worker wait at home. On return, the runner sends its own results only (transcript, files, unlanded commits). Shared actions are never queued: the worker sees what happened and asks again, and home decides on the rights held **now** |
| **Two copies of one worker** | Prevented by a five-minute lease. A runner that cannot renew it stops its worker, and home starts the worker elsewhere only after the lease has ended. Each lease has a number that only rises, and home refuses anything carrying an old one, so a copy that ignores its lease can change nothing |
| **Provider keys** | API keys stay behind the credential proxy (step 5) and never reach the box. A runner never holds the owner's personal subscription login. Until the proxy covers a provider, a box uses a separate account, or a workspace key behind the proxy, with its own spending cap and revoked when the box ends. Which one is the owner's decision, below |
| **Setup** | One path for both. amux.io/start and a box use the same bootstrap, the same amux binary, updater and health check, with one setting: `home` or `runner`. A runner starts without the store, dashboard and sign-in door. The proof is that both kinds build from one bootstrap in one test |
| **Seeing it** | Its workers appear in the normal Workers list, marked with the machine. The box's own dashboard and the tunnel to it are removed. Its desktop view opens through home |

**What is inherited and what is not.** Settings, rules, skills, memory and boundaries are inherited. Home works
them out and sends them with a version; a change reaches the runner before its next turn. **Access and secrets
are not inherited.** Each box is granted its own, a box can narrow a boundary and never widen one, and home
checks boundaries on every shared action, because a box could be tampered with.

**What this replaces.** On 2026-12-14 the owner said a box "should be a copy of the amux server without all the
workers". This plan replaces that. Three requests from the same day stand: the same providers and settings as
local, the most secure connection possible, and no second deployment workflow. `amux-box.md` still describes
what runs today, and it is rewritten when the runner replaces it. Boxes keep working as they do now until then.

**The cost of this design:** a box depends on home. If home is a laptop that sleeps, its boxes pause. Work that
must run through the night needs a home that is always on, such as an amux.io server.

**Tests:**

1. **Same worker, two places.** One worker runs locally and on a box. Its effective settings, rules, skills,
   memory and boundaries are identical, apart from a named list of machine facts and box grants. In both it can
   message, be messaged, hold a goal, run on a schedule and land a change, and the records differ only in the machine.
2. **Cut the connection** in the middle of a turn, for one minute and for ten. Nothing is lost or done twice, and
   there are never two copies. Repeat with the box's clock wrong.
3. **Remove a grant while the box is cut off.** The worker's fresh request after it returns is refused.
4. **Kill the box.** The worker starts again at home with its transcript and commits, at most one minute old.
5. **Search the box after real work**: disk, memory, environment, key stores and each provider tool's own folder,
   for provider keys, sign-in tokens and secrets planted at global, group and worker scope. None are there.
6. **A runner listens on nothing**, whatever its settings say.

**Order:** needs steps 1 and 2 (proven identity, one permission check) and the proxy from step 5. It is built in
step 7. Nothing is built from this section before then.

**Conditions from `mixpeek-security`, 2026-12-26 (approved with these).** Home treats every box as if it could lie:

- **Its own identity.** Each box has a short-lived credential tied to its id, proved at setup where the cloud
  supports it, and replaced often. Home accepts a message only for a worker whose lease that box holds now.
- **No replays.** Every message has an id and a sequence number, and a repeated or reordered batch is refused.
- **Commits.** Home stamps where they came from and for whom; a box cannot write those lines. They pass the
  normal land gate.
- **Its transcripts and files are untrusted.** They are scanned for secrets on arrival, never shown as HTML and
  never given to another worker as instructions.
- **Its desktop view** is one stream with its own sign-in for each view. The owner's cookie never reaches the
  box, and the box reaches nothing at home but its runner channel and that stream.
- **Settings cross by an allowlist** of ones marked not secret, never by judging a name.
- **A runner has no store, sign-in door or listening port**, by build or mode, not by a setting alone.

## Security conditions

From `mixpeek-security`'s review of this plan, 2026-12-26. All were accepted, and it confirmed the text the
same day, which released its two holds. Each is part of its step's
finish line, and each is a test, not a promise.

| Step | Verdict | Conditions |
|---|---|---|
| 0 | Approved | "Attack tests that cannot pass by accident", below |
| 1 | Approved with conditions | "One door", below |
| 2 | Approved with conditions | "Retiring an old check", below. The land waits for the blind test of the held branch |
| 3 | Approved to build | Built-in features may move under the never-move list and the app-table rule below. A live-data switch still needs the owner's yes |
| 4 | Approved with a condition | Craft has its own origin before rooms go live. Room messages are checked against a schema, capped in size and never HTML |
| 5 | Approved to build | The credential proxy and the escape suite are reviewed before live |
| 6 | Approved with a condition | Previews follow "Copies of real data", below |
| 7 | Approved with conditions | "Offline tokens", below |
| 8 | Approved with a condition | Exported media names the workspace. People's names are off unless the owner turns them on; worker names and internal ids stay out |
| 9 | Approved with a condition | Replay data stays in the workspace and drops message bodies unless the owner allows them. A proposed fork never widens a grant |

**One door (1).** The server strips every identity header from an incoming request and adds back only what
it proved. The proven-caller type has no public constructor and cannot be read from a request body. CI
counts direct header reads, and identity headers that internal callers set. Neither count may rise. A request that proves nothing is anonymous and
gets health alone; before the door ships, every internal caller that needs a token is listed and given
one. The cloud gateway's word on who a person is must be a signed statement, checked on every request,
and refused when it cannot be checked.

**Retiring an old check (2).** Three phases for each access family: `authorize` runs beside it and
logs disagreements, without data; then both must allow, and a refusal by either wins; then the old check
is deleted, after a week of real traffic with no disagreement. First, a table here names each of the 24
families, its extra conditions and the named, tested rule that replaces each. **That table is not written
yet. No family moves, and phase one does not start, before `mixpeek-security` has reviewed it.**

**Never moves into a table a grant can reach (3):** vault values and keys; the key that signs
ledger checkpoints, which stays in a key service and off the disk; owner proof; worker, session
and access tokens; mail and connector tokens; payment and card data; held outbound messages and approval
records; the boundary registry and guard settings; and the ledger, where no grant can change or delete a
row, the owner's included. They stay in server-only stores that no grant type can name. The CRM starts
owner-only, each worker needs its own grant, and personal fields have column grants from the first day.

**An app's private tables (3).** A migrated table gets exactly the access its app had and no workspace
default. The migration prints grants before and after for each table, and a test proves that a second app
of the same owner is refused.

**Forks (3).** A fork keeps its link to the source and is read through both: the holder's rights now and the
source's row, column and history rules. Losing the source ends the fork's view of those rows. An
export of a fork, or a copy made from it, passes the same check.

**Copies of real data (every replacement, 6).** The new path never writes to production. One switch cuts
every outside effect (messages, webhooks, payments, schedules, worker wakes), with a test that a send
leaves no outbound record. Comparisons keep hashes and counts, never contents. A copy has the source's
encryption, grants and a delete date, and its deletion is checked. A preview needs sign-in and holds only
rows the previewing person may read.

**The credential proxy (5).** A credential is bound at install to one person, app, host and path prefix. No
redirect leaves that host, every use is logged, and apps reach no network by default. Results sent to an
outside MCP host never carry secrets or another person's rows.

**Offline tokens (7).** They live five minutes at most. Each machine follows revocations and refuses all
offline tokens when its feed is more than 10 seconds old. Grant changes, secrets, outside sends, payments
and publishing always check online. Signing keys are per workspace, in a key service, rotated, and never
on the disk.

**Attack tests that cannot pass by accident (0, 2, 9 of the story).** Each attack has a twin: the same path
with a real grant, which must succeed. A refusal must carry `authorize`'s reason code, so a missing route
or a crash does not count. CI removes each check in turn on every relevant change, and the named step must
go red. The reference model and blind attacks are written by an agent that sees the spec and never the
code. Random cases include false claims of who a worker acts for, tokens older than a revocation and
stale forks. Step 5 of the story also checks sort order, page cursors, errors and the change feed. Step
13 also checks tokens and forks made before the revoke, and runs on the second machine too.

**Switched off** means the server refuses the route by default, with a test that a request reaches nothing.

## Order and owner

```
0 harness ─┬─ 1 identity ── 2 permissions ── 3 tables ─┬─ 4 live Craft
           │                                           ├─ 7 scale
           ├─ 5 safe apps ───────── before anything public
           ├─ 6 pipeline
           └─ 8 lineage (columns land with 3) ───────── 9 learning
```

**`amux-platform` owns every step, start to finish** (owner, 2026-12-26: "i want this worker to own
everything and not rely on anyone else"). It designs, builds, tests, measures, lands and checks each one
live, with its own subagents when it needs more hands. No step waits for another worker to build something.

- **Work others began is taken over, not redone.** Their commits are the starting point and keep their
  authors: the held `authorize` and table store (`km89-access`, f7a24f1d3), and journey 1 from
  `audit-amux-jqcf` (the CRM as a sheet, 23c84005e, not yet compiled or tested). Journeys 2 to 5 start here. If a handover does not come, it is built here from what is on main.
- **One exception, already running on live data:** the ledger repair the owner approved in
  `resume-database-jj3t` finishes where it is. Two repairs of one database at once could damage it. Step 1
  does everything else meanwhile.
- **`mixpeek-security` reviews and builds nothing.** It reviews this plan now, and each security change
  before it goes live (A22). This worker writes the attack tests and fixes what the review finds. While a
  review is pending the change stays switched off, and the next step goes ahead.
- **One step is switched on at a time**, so a drop in a score has one possible cause.

## Milestones

| Milestone | Lifecycle score | A person can |
|---|---|---|
| **A. Measured** | Baseline, whatever it is | Watch the test fail honestly at each missing step |
| **B. One table, many apps** | 1 to 7, 12, 13 | Use the CRM, a spreadsheet and their own app on one table |
| **C. Safe to open** | adds 8 to 11 | Give an app to customers |
| **D. Many machines, and it learns** | 15 of 15 | Grow past one server |

## Risks

- **A half-finished rewrite is worse than either system.** So one replacement at a time, each old path deleted
  before the next starts, and no big-bang switch.
- **One worker is one point of failure.** So the plan, scores and rounds live in the repository, each step lands
  in small commits, and any worker could pick it up from main.
- **The builder grades its own work.** So each step has a second model or a negative control that did not come
  from the code under test, and security review is by someone else.
- **The benchmark becomes the goal.** Hence the untuned workload and the lifecycle score as a guardrail.
- **Security waits hold everything.** Work continues on the next step with the reviewed one switched off.
- **Shared runners are noisy.** Only comparisons within one job count; absolute targets are read from the
  median of five jobs.

## The owner decides

1. A separate domain for app origins (money). Blocks step 10 of the test in public, nothing before it.
2. PhotoCraft and AniCraft: keep or remove until Craft has its own origin.
3. Each switch of live data to a new store, when its copy has been verified.
4. How boxes sign in to Claude and other subscriptions. On 2026-12-14 the owner asked for the same accounts and
   rotation as local. The security review says a runner must not hold personal logins. The choices are a separate
   account for boxes or an API key with a cap (both cost money). Needed by step 7; today's boxes do not change.
5. A paid quiet machine for the 10,000-principal runs, if free runners prove too small. Not needed yet.
