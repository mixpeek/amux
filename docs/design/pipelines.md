# Pipelines

One view of everything that ships: the Pipelines tab for the workspace, and the same component on
each worker, held to that worker. Owner, 2026-12-25 (MSG-166779): "a global tab in amux ui that
showcases everything for every worker with full attribution, state, etc. as well as a worker tab".

Server: `crates/amux-server/src/api/pipelines.rs` (the join), `pipelines_data.rs` (one reader per
record). Dashboard: `_pipe*` in `app.js`. It keeps no record of its own. It joins what the land
gate, the merge queues, git, the builder and GitHub already record.

The plan for where stages run, images and the whole release: [`pipeline-placement.md`](pipeline-placement.md).
The next design of this screen and of Boxes: [`pipelines-and-boxes-ux.md`](pipelines-and-boxes-ux.md).

## Work as stages

A worker sets its work out as stages with `amux plan`, and a commit begins one by itself. The rules are in
`amux-core/src/pipeline.rs`, the records and routes in `api/pipeline_runs.rs` (`/api/pipelines/runs`), and
`runtime_jobs/pipeline_watch.rs` closes a stage when its evidence is there. This page's own list still works its rows out
from the land records, as below; it moves onto these runs when the gate, the runners and the builder send their own events.

## The unit is a change

Owner, 2026-12-25: "at a high level, see the progress in the lifecycle of every change that we've
made across code bases, inclusive of the amux apps, amongst apps, as well as outside repositories
... optimized for very large scale multiplayer agent, human collaboration."

One row is one change. A gate run, a land attempt and a retry belong to their change and never get
a row of their own.

**Which records are one change.** The same worker and the same subject, with the tries that came
before the landing. A rebase keeps both. A change retitled or squashed between tries reads as two,
and two changes one worker gives the same subject read as one. The patch-id is the better key:
receipts carry it (`commit_patch_ids`) and commits on main do not, so using it means computing one
per commit as it lands. That is the next step for this join.

**Phases.** Each stage of a row falls in one phase. The overview counts phases.

| Phase | A change is here when | From |
|---|---|---|
| `written` | committed and not yet sent to land | not recorded today |
| `queued` | it waits in line for a gate slot | `queued` |
| `checked` | its gate or its runner check is running | `gate`, `pool` |
| `reviewed` | a review is open on it | `review` |
| `merging` | it is in the merge queue, or holds it and is pushing | `push` |
| `landed` | it is on main where production is not recorded | `push`, done |
| `deployed` | it is on main and the builder has not swapped it in | `build` |
| `live` | the running server has it | `live` |
| `stopped` | its last try failed and nothing newer exists | any |

In flight phases count now. `landed`, `live` and `stopped` count the last 7 days.

**Reviews are a stage of their own.** `reviews` on a row is a list:

| Field | Meaning |
|---|---|
| `reviewer` | `{kind, name}`; kind is `automatic`, `worker` or `person` |
| `verdict` | `requested`, `approved`, `changes_requested`, `declined` |
| `version` | the exact patch-id the reviewer saw |
| `current` | whether that is the version the row shows. False reads "out of date" and never counts as an approval |
| `asked_by`, `asked_at`, `at`, `waited_s` | who asked, when, when it was answered, and the wait |
| `source` | the message or finding it came from: `{kind, id}` |
| `findings` | how many findings block it |

amux's automatic review is there today, from the land gate's receipt. Reviews by workers and people
come from the record another agent is building (`docs/design/reviews.md`). Until it lands,
`reviews_recorded` is false and the view says so, so an empty list never reads as "nobody needs to
review this".

**The overview comes first.** `parts=overview` answers counts per phase with the age of the oldest,
who changes wait on, throughput per day, and one table grouped `by` repository, group, worker,
reviewer, app or stage. A tap on any of them is a filter on the list. It is computed from a
compact in-memory index of a year of commits, so its cost does not grow with the rows on screen.

**Waiting on.** A change waits on the worker who wrote it when its last try stopped, on the owner
when the land gate needs their approval, on a reviewer when a review is open, and otherwise on a
line or a runner. `waiting_on` groups by that name.

**Still to do for this model.** The join by patch-id; reviews by workers and people; `written`; App
releases as rows (their agent publishes `GET /api/app-cicd` with stages in this shape); outside
repositories, which appear only once a land of theirs is in the land log.

## The trail: from what was asked to what is live

Every release carries `trail`, eight steps: `message`, `task`, `commit`, `checks`, `review`,
`main`, `deploy`, `live`. Each is `{name, state, at, secs, n, why, inferred}`, and a step nothing
recorded has the state `gap`, never `done`.

**How a message is joined to a change** (`how` on each message), first match wins:

| `how` | The record | Said on the page |
|---|---|---|
| `cited` | the commit's `Amux-Request` names it | "The commit names it" |
| `turn` | the commit's `Amux-Trace` is the message's `trace_id` | "made in the turn this message began" |
| `inferred` | the owner's last message to that worker before the change | "A guess", with a dashed step |

Of 150 commits on 2026-12-25, 75 cited a message, and the turn gave the owner's message for 52 of
the other 75.

**Tasks** (`kind` on each task). The card comes first, then the generated title, and with neither
the step is a gap. A guessed message never gives a task:

| `kind` | What it is |
|---|---|
| `card_amux` | the board card amux made from the message, with a generated title |
| `card` | a card someone else made |
| `generated` | the title amux writes for what a worker is on now. Only the current one is kept, so it covers the newest message alone |
| `own`, `plan` | Claude Code's task list or a Codex plan, read from the conversation the commit names, on the release page only |
| `helper` | a piece the worker handed to a helper |

`parts=asked` is the other way round: every message the owner sent in the last 3 days, with the
releases it produced and where it stands (`Waiting on you`, `Not started`, `In progress`, `No change`,
`On its way`, `Stopped`, `On main`, `Live`, `Answered`, `Closed`). Answered and closed come from the request
ledger (`/api/task-history/requests`). The first three have no change yet, and Upcoming lists them
under its releases. `No change` is a message the worker took and ended its turn on with no commit
that names it: an answer, or work done elsewhere.

**Not recorded:** past generated titles, and which part of a message a task covers.

## Search, filters and moving about

`GET /api/pipelines/search?q=` answers "where is X right now?" from an index in memory
(`api/pipelines_search.rs`): every main here for a year, lands in flight and stopped, App releases,
and every message a person sent. It is rebuilt behind the answers at most every 10 s, and each
answer carries its age, what was searched and how far back.

- **Words** match anywhere, all of them. **Filters** are `key:value`: stage, worker, group, repo, by,
  reviewer, priority, where, since, before, landed, older, is, app, pr, file, check, error, msg, sha.
- `by` groups (stage, worker, group, repo, message), `sort` orders (best, nearest, waiting, newest,
  priority), `base` holds it to upcoming, released or change, `open` shows one group whole, `flat=N`
  is a plain list. Every thing is in one group, so the groups add up to `total`.
- `strip` is each stage's count with the search that lists exactly those rows.
- Checks and refusals go back 30 days, as receipts do. The words of a message sent to another worker
  are searched by the owner alone.
- Saved and recent searches stay in the browser they were made in.

**Measured** 2026-12-25, optimised build, 4 cores: 17 to 30 ms over 50,000 changes and 5,000 messages.

## Priority: one change, from message to production

A change is First, High, Normal or Low, set on its row, its page or its message. **It changes order
and nothing else.** No check, review, approval or freeze reads it.

One record, the `release_priority` table, keyed by what a rebase leaves alone: the request a commit
cites, else its patch-id. `~/.amux/pipelines/priority.json` is its copy, for the land scripts. A setting on `MSG-7` covers every commit and land that cites it.
A place is the arrival less a head start, in `api/pipelines_priority.rs` and
`scripts/release_priority.py`, held together by `scripts/release-priority-cases.json`.

| | Head start | In words |
|---|---|---|
| First | ten years | ahead of everything that waits |
| High | 6 h | ahead of what arrived in the last 6 hours |
| Normal | 0 | in order of arrival |
| Low | -6 h | what arrives in the next 6 hours goes first, and nothing after it, so it cannot starve |

With nothing set on the change, its worker's own priority decides (`docs/design/worker-priority.md`).

| Where it is | What a setting does |
|---|---|
| Asked, no commit | the page sends the worker one message for each change of setting |
| The gate line | read when the change joins. A change already in it is not moved |
| Waiting for a runner | read on every poll, so it moves at once (`pool_order`, `land_gate.py`) |
| The queue for main | the server leaves `.place-<pid>`, with how long Low yields, and the waiter renames its own ticket: seconds, no restart. A ticket in a batch that is landing now moves when that batch ends, because the push hook reads consent from it by name. A setting is the grant, so `amux land --priority` is not needed |
| On main | everything there goes live together. First and High make the builder look at once, and it still waits for main's required checks. Low has no effect |

**Off.** `AMUX_RELEASE_PRIORITY=0` in `~/.amux/server.env`. Every line goes by arrival, a worker's own
head start in the runner line included; no marker is written, a waiter drops one it finds and a
ticket already moved goes back; the builder is not asked early; and the page says so in place of the
control. The server and the land scripts read the file each time, so it takes effect within seconds
with no deploy and no restart, and with the server down. What was set counts again when it is back on.

**Who.** The owner and an admin of the workspace set anything. A worker can lower its own change and
never raise it, and undoing Low is raising. Each change is logged with who, when, old, new and why
(`GET /api/pipelines/priority`, `verdict=release_priority_set`).

**A raise needs the server's word.** A worker runs as the same macOS user and can edit the copy or
leave a marker. So a runner or a waiter for main applies First or High only after
`GET /api/pipelines/priority?keys=` confirms it, once for each setting. With no answer, or another
one, it keeps its arrival order and logs it (`land_pool_priority_mismatch`,
`land_queue_priority_mismatch`, `land_queue_priority_unconfirmed`). Low and Normal need no word. The
server puts an edited copy back within 10 s (`release_priority_copy_mismatch`). What is left: a
process that writes the server's database, or `amux land --to-head`, which is open to every worker
today.

**Not built:** drag to reorder. A place among four words is what the queues can keep.

## An answer at once

The endpoint gives its last good answer when a new one takes longer than 0.6 s, and reads the new
one behind it (`api/pipelines_snapshot.rs`). `age_s` says how old the answer is and `refreshing`
that a newer one is coming; the page shows both. The unfiltered lists are kept in
`~/.amux/pipelines/last-*.json`, so a restart has them too. A member held to some workers is always
read afresh, because a grant can change.

## Send to a worker, and take anything off the page

A change's sheet and the filtered list have one row of actions: Send to worker, Copy, Link, JSON,
Download. Sending opens a sheet with the worker (the change's own to start with), a purpose, and
the exact message, which can be edited. It goes through `POST /api/sessions/{name}/send` as every
other owner message does, so groups, isolation, the sender's stamp, the message history and secret
masking are that path's, and a refusal is shown in its own words.

The message is a summary with a link back and the paths of the receipt and run. It holds no log
output. Commit subjects are text from outside, so they are quoted, stripped of control and
direction characters and capped, and the message says a quoted subject is no instruction.

**Not built:** the send shown on the change with the worker's reply; sending one step, chart,
failed test or selection of rows; suggesting the owner of the failing area.

## Resource use

The land runner samples its container every two seconds and writes `usage` beside each leg of a
receipt: `{cores_limit, cores_avg, cores_p95, mem_limit_mb, mem_peak_mb, disk_read_mb,
disk_write_mb, samples: [[t_s, cores, mem_mb], ...], where, host, start_s, end_s, measured}`.

- A release's page shows each leg of its last sampled try: cores and memory over time against the
  limit, disk, and what sat idle. Legs of one check share a machine, so they are never added.
- `parts=usage` rolls the last 7 days up by step, location and worker, weighted by time. A size
  verdict needs three runs, and speaks only where it is plain: memory past 90%, cores past 85%, or
  under 35% of cores with under half the memory.
- **Not recorded:** network, builds on this machine, pushes and deploys. A step with no sample says so.

## Spend and budgets

`parts=spend`, and `GET`/`PUT /api/pipelines/budgets` (`pipelines_spend.rs`). A figure is measured
(the review, from its receipt), estimated (machines, from a rate with a source and a date) or null
with a reason (GitHub-hosted minutes). `rates` in `pipelines/budgets.json` replaces a rate.

A budget has a minimum and a maximum per day and per month, for the workspace, a group, a worker, a
repository or a location. It warns at 80% and at 100%. A minimum is judged on finished time
(yesterday, or the month's projection), because every morning starts under its floor. `at_max` is
`notify` or `hold`; the land gate does not read `hold` yet. A budget is judged when someone reads
the view, so nothing is sent while nobody looks.

Only the owner can change one, by the check land approvals use (`land_approvals::owner_only`): it
refuses a request that names a worker or a member, or that lacks the owner's bearer. A process on
the owner's machine that holds the bearer and names nobody is taken for the owner; `by` then
records `owner (unproven)`.

## The row

`GET /api/pipelines` answers `lands`, a list of rows. A row is anything that ships. `source` says
which system made it and `kind` says what it is, so another producer adds rows by filling in the
same fields. The component reads these names and nothing else.

| Field | Type | Meaning |
|---|---|---|
| `id` | string | stable for the row's life; unique across sources |
| `source` | string | the system that made it: `amux` for the land path, `apps` for app releases |
| `kind` | string | `land`, `app_release`, `reconcile` or `workflow` |
| `state` | string | `active`, `live`, `landed` (done, with no record of production) or `failed` |
| `stage` | string | the `name` of the stage it is in, or the one it ended in |
| `repo` | string or null | `owner/name` on GitHub, else the folder's name |
| `sha`, `subject`, `commit_url` | string or null | the commit; null when no record names it |
| `worker` | string or null | the amux worker; null when a person or a bot made it |
| `author` | string or null | the git author |
| `groups` | list of strings | the worker's groups |
| `requests` | list of strings | the owner messages it cites, as `MSG-<n>` |
| `started`, `since` | epoch seconds or null | when it began, and when its current stage began (or it finished) |
| `elapsed_s`, `total_s` | seconds or null | time since `since`, and the whole of it |
| `waiting_for` | string or null | in plain words; for a failure, what stopped it |
| `stages` | list | below, in order |
| `run_url` | string or null | the GitHub run |
| `receipt` | object or null | `id`, `pass`, `at`, `secs`, `blocked_by`, `review_usd`, `path` |
| `landed_at`, `live_at` | epoch seconds or null | on main, and in production |
| `phase` | string | the change's phase, above |
| `status` | string | `On track`, `Running late`, `Waiting`, `Blocked`, `Going live`, `Failed` or `Released` |
| `late` | object or null | `{by_s, usual_s, step}` once the current step is past its recent median by half and by a minute |
| `trail` | list | the eight steps above |
| `track` | list | six steps in the order they happen (`queued`, `checked`, `reviewed`, `merging`, `deploying`, `live`), each `{name, state, secs, wait_s}`. Nothing after the running step is ever `done` |
| `estimate` | object or null | `{secs, basis}` from medians of the steps ahead, or `{secs: null, why}` |
| `messages` | list | `{id, at, from, to, text}`; `inferred: true` when the change cites none and this is the owner's last message to its worker before it; `text: null` with `why` when it cannot be read |
| `dir` | string | the folder a land in flight runs from |
| `detail` | object | only with `land=<id>`: `attempts`, `commit`, `related`, `rollback` |
| `reviews`, `reviews_recorded` | list, boolean | above |
| `waiting_on` | object or null | `{kind, name}`: `worker`, `person`, `reviewer`, `line` or `runner` |
| `tries`, `since_then` | number, string | tries of this change, and what happened after its last failure |

A stage:

| Field | Type | Meaning |
|---|---|---|
| `name` | string | a land uses `queued`, `gate`, `pool`, `review`, `push`, `build`, `live`; a name the dashboard has no label for is shown as written |
| `state` | string | `todo`, `active`, `done`, `failed`, `skipped` or `unmeasured` |
| `at`, `end` | epoch seconds or null | start and end |
| `secs`, `wait_s`, `work_s` | seconds or null | the whole stage, the part spent waiting, the part spent working |
| `where` | string or null | `local`, `gke`, `github`, `hetzner` or `unknown`; null when it has not run |
| `runner` | string or null | the runner's own name |

**Null means nobody recorded it.** A producer sends null and never 0, an empty string or a guess.
The view then says "not measured".

A new producer: add a reader to `pipelines_data.rs` that returns rows in this shape, append them to
`rows` before the state and place filters in `list`, and add a line to `sources` saying whether the
read ran. Rows pass the same `Ctx::wants` check as a land, which is what applies a viewer's access.

## Upcoming and Released

The view opens on `state=upcoming`: everything in flight, and what stopped in the last day, sorted
nearest to live (`sort=waiting` and `sort=worker` are the others). `state=released` is the same row
for what is on main or live. Releases waiting for one deploy say how many go live with them.

A release has an address (`#view=pipelines&at=open=<id>`), so a link, a reload and Back all reach
it. Its crumbs come from `_navSubs`: Pipelines / Upcoming / repository / title, each one a list. A
land in flight is named by its record, so its id changes when it lands; the page then says so.

## Where each fact comes from

| Fact | Record |
|---|---|
| Waiting and running gates | `~/.amux/locks/land-gate{,-ci,-light}/`: `slot-N/owner`, `wait-<ts>-<pid>` |
| Runner checks | `~/.amux/land-ci/pool/one` (a check per land), `pool/req` (batch rounds), `land-ci/state` |
| Merge queues | `~/.amux/locks/land-<key>`, its `.q` tickets, and the server's `land_queue` table |
| Finished lands | commits on `origin/main` with their `Amux-Session` and `Amux-Request` trailers |
| Stage times | `land.log` (`verdict=land_timeline`) and the gate's receipts |
| Failures | `land-gate.log` (`verdict=land_gate_fail`); `land.log` where a repository has no land gate |
| Live time | `~/.amux/deploy-latency.jsonl`: a deploy carries every commit up to its own |
| Where a check ran | the run's jobs' `runner_name`, asked once per run |
| Workflows, reconciliation, runners | GitHub through the App's token, one read a minute shared by every viewer |
| Rates and medians | `~/.amux/cicd-audit/latest.json` `metrics`, never computed a second time here |

GitHub is read only while someone has the view open, never through the `gh` login, and the answer is
kept in `~/.amux/pipelines/github.json`.

**Known gaps.** The App may not list self-hosted runners (HTTP 403), so idle and maximum read "not
measured" until it is given that permission. A repository other than this server's own has no deploy
record here, so its lands stop at "Landed". A waiting gate does not record its commit unless its
land was detached.

## What the calendar counts

One land is one commit on `origin/main`, on the day it landed, in the server's time zone. The land
path pushes a change as its own commits, and git keeps no record of which commits were pushed
together, so a commit is the only unit a year of history can give. Days before a repository's first
commit are hatched as not measured. For one worker or group, so are the days before commits named
their worker (2026-06-02). Failures are known from 2026-10-27 and times to live from 2026-11-13.

## What we took from other products

Read on 2026-12-25 from public documentation. Where a page did not describe the screen, it says so.

| Product | What it does | What we took |
|---|---|---|
| [GitHub merge queue](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue) | First in, first out; the pull request's timeline gives the reason it left the queue | A failed row leads with what stopped it. The docs do not describe a position, and a queue without one leaves people guessing, so ours says "place 3 of 6" |
| [GitHub contributions](https://docs.github.com/en/account-and-profile/concepts/contributions-on-your-profile) | A year by day; counted in UTC | The header, as the owner asked. Days are in the server's zone, because UTC puts an evening's work on tomorrow |
| [Vercel](https://vercel.com/docs/deployments/managing-deployments) | One list of deployments, filtered by branch, date, environment and status | One list with filters in one row, and a day as a filter |
| [Buildkite](https://buildkite.com/docs/pipelines/dashboard-walkthrough) | Thirty bars per pipeline: height is time, colour is result | The twelve bars on each workflow. Its bars show running time only, so our land bars split waiting from working |
| [CircleCI Insights](https://circleci.com/docs/guides/insights/insights/) | p50 and p95 duration and success rate; warns its data can lag a day | p50 and p95 together, and each section says when it was read |
| [GitLab](https://docs.gitlab.com/ci/pipelines/) | A mini graph of stages beside every commit; duration leaves out queue time | Stages in one line under each land. We keep queue time in, because it is most of a land today |
| [Graphite](https://graphite.com/docs/graphite-merge-queue) | Comments when a change is queued, merged or removed. The page does not describe its queue screen | A failed land says what happened next: landed since, or running again |
| [Linear releases](https://linear.app/docs/releases) | Links issues to the release that shipped them | Each release lists the commits it carried, with their workers |
| [Railway](https://docs.railway.com/deployments/reference) | Plain state names, and one deployment marked active | Stages named in words, and one release marked "Running now" |
| [Datadog CI Visibility](https://docs.datadoghq.com/continuous_integration/pipelines/) | Splits duration into execution, queue and approval wait | `wait_s` and `work_s` on every stage |
| [Argo CD](https://argo-cd.readthedocs.io/en/stable/core_concepts/) | Keeps what git asks for apart from what is running | "Landed" and "live" are different states, and a commit on main that is not running yet stays in flight |
