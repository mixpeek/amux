# Pipeline opportunities

Where CI/CD time or money can be cut, and one press that starts a worker on it. Owner, 2026-12-25
(MSG-166909): "ways to showcase areas where cicd can be reduced ... very agentic so I just see
things, press a button or something and a home -> worker (ephemeral) is spun up that works on it".

- Engine: `scripts/cicd_opportunities.py`. It computes from records and calls no model.
- Server: `crates/amux-server/src/api/opportunities.rs`. It runs the engine every hour, serves the
  answer, keeps each one's state, and starts the work.
- View: Pipelines, Savings (`_pipeSavings` in the dashboard). Each one shows its estimate, or why
  there is none, its evidence, and "Fix it", which calls `start`.

## API

| Call | Who | Answer |
|---|---|---|
| `GET /api/pipelines/opportunities[?state=&kind=&repo=]` | the owner; workers that are not isolated | the list, below |
| `POST /api/pipelines/opportunities/{id}/start` `{provider?, model?}` | whoever may start Home Work, except an isolated worker | `{ok, id, worker, title, repeated, state}` |
| `POST /api/pipelines/opportunities/start` `{ids: [...]}` | the same | `{ok, results: [{id, ok, worker?, repeated?, error?}]}`, ten at most |
| `POST /api/pipelines/opportunities/{id}/dismiss` `{reason}` | the owner | `{ok, id, state: "dismissed"}`; a reason is required |
| `POST /api/pipelines/opportunities/{id}/restore` | the owner | `{ok, id, state: "new"}` |
| `POST /api/pipelines/opportunities/refresh` | the owner | `{ok, running: true}`; the answer arrives on the next GET |
| `GET`, `PUT /api/pipelines/opportunities/settings` | read: as the list; write: the owner | below |

An invited member is refused on all of them, as on `/api/work`. A refusal is
`{ok: false, error, why?}` with the status code; show `error` as written.

### The list

`{measured, why_unmeasured, n_considered, at, running, window_days, opportunities, detectors, counts, settings}`

- `at` is when it was computed, in epoch seconds, or null when it never was.
- `counts` is `{new, in_progress, landed, dismissed, no_longer_true}`, before the filters.
- `detectors` is `[{detector, measured, why_unmeasured, n_considered, found}]`. Show the ones with
  `measured: false` under "Not measured", with their reason. An empty list from a detector that ran
  means it found nothing.

### One opportunity

| Field | Type | Meaning |
|---|---|---|
| `id` | string | stable while its subject is the same |
| `rank` | number or null | 1 is the best; null when the records no longer show it |
| `kind` | string | see Kinds |
| `repository` | string | `owner/name` |
| `title` | string | plain words |
| `evidence` | list of strings | one fact each |
| `links` | list of `{label, href}` | |
| `population` | `{n, what, from, to}` | what it was measured on; times in epoch seconds or null |
| `saving.seconds_per_land` | number or null | an estimate; null with `saving.seconds_why` |
| `saving.usd_per_month` | number or null | an estimate; null with `saving.usd_why`. `0` means it is known to be free |
| `saving.runner_minutes_per_month` | number or null | an estimate |
| `saving.how` | string | how the estimate was made and what it assumes |
| `saving.estimate` | true | always; label it |
| `risk` | `{level, why}` | `low`, `medium` or `high` |
| `confidence` | string | `high`, `medium` or `low` |
| `goal`, `files`, `subjects` | string, lists | what the worker is told |
| `protected` | boolean | it touches a security, approval, data or migration test, so only "make it faster" or "fix it" is offered |
| `owner` | `{worker, why}` or null | the worker whose commits touched these files most |
| `measure` | `{name, args, unit, value, n, why}` | the number it is judged by, before and after |
| `still_true`, `still_true_why` | true, false or null | null: could not be checked this time |
| `checkout` | string or null | the repository's folder on this machine; null means no worker can be started on it |
| `state` | string | see States |
| `work` | object or null | `{worker, title, started_at, started_by, before, commits, landed_sha, landed_at, attempt, ended}` |
| `result` | object or null | after landing: `{verdict, measured, before, after, saved, unit, n, need, why}` |
| `safety` | object or null | after landing: `{ok, findings}` from the change guard |
| `dismissed` | object or null | `{reason, by, at}` |
| `returned_because` | string or null | why a dismissed one is back |

A worker that stopped with nothing landed leaves the opportunity `new` with `work.ended: true`.

**States:** `new`; `in_progress` (with `work.worker`); `landed` (show `result` beside `saving`);
`dismissed`; `no_longer_true`.

**`result.verdict`:** `waiting` (fewer than `need` records since it landed), `saved`, `none` (under
5% either way: say it saved nothing), `worse`, `unmeasured`.

**Kinds:** `slow_test`, `never_failed`, `redundant_tests`, `flaky_test`, `red_on_main`,
`duplicate_check`, `irrelevant_runs`, `repeated_build`, `wait`, `runner_size`, `retry`,
`cancelled_runs`, `unread_workflow`, `red_schedule`, `large_artifact`.

### Settings

`{auto, max_running, max_usd_per_day, repos, spent_today_usd, spent_measured, running}`. `repos`
lists the repositories read besides this server's own, as `owner/name`. `auto` is false
until the owner turns it on. With it on, the hourly job starts the best new, low-risk,
high or medium confidence ones while fewer than `max_running` (2) run and today's spend by these workers is
under `max_usd_per_day` (20). If the spend cannot be read, it starts nothing. A person's press is
not held by the caps.

## Rules

- **One worker each.** Pressing twice returns the same one with `repeated: true`. After its worker
  is archived with nothing landed, a press starts a new attempt.
- **The work is a Home Work item**, made by the same code as `amux work` and `POST /api/work`, in
  its own copy of the repository. A repository with no checkout on this machine is refused.
- **A dismissed one returns** only when its evidence changes: its number is half as large again as
  when it was dismissed, or a quarter of what it names is new.
- **Landed** is a commit on `origin/main` that carries the worker's `Amux-Session` stamp.
- **The saving after landing** is read by the same function that gave the evidence, over the
  records since the commit.

## Safety

- Files and tests whose name says security, approval, isolation, data, migration and the like are
  left out of `never_failed` and `redundant_tests`.
- No opportunity proposes deleting a test. The goals are faster, only when relevant, a later stage,
  or one test instead of two that cover the same code.
- `scripts/cicd_opportunities.py --check-change origin/main..HEAD` refuses a commit that removes,
  skips or weakens a test with no `Coverage-Proof:` line, one that touches a protected test in that
  way at all, and one that changes what is run with no `Stops-Running:` line. The brief tells the
  worker to run it. The server runs it again on the landed commit and shows `safety`.
- The land gate runs the same guard for a worker the server started on an opportunity, and blocks
  the land (`opportunity_refused`). A guard that could not run blocks it too. Other workers' lands
  are not held to it.
- **Not enforced:** a repository that does not land through amux's land gate. There the guard runs
  only from the brief and after the landing.

## How the estimates are made

Each carries its own `how`. In common: the window is 14 days. Seconds a land are seconds over
distinct changes checked, so a change checked four times is one land. The legs of a check run side
by side, so a cut counts only where that leg was the longest. Dollars use the rates in
`docs/design/pipelines.md` ("Spend and budgets"), and GitHub's list prices.

Rank is hours of waiting a month, plus dollars a month, plus a tenth of the runner hours, times 1,
0.7 or 0.4 for confidence.

## Not measured

Idle or oversized runners (the App may not list them, and pods do not report their use), image size
and pull time, the time of one Rust rerun, the second run on main that proves a failure is not the
change's, and per-test times for repositories other than amux.
