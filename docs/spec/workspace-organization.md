# Organizing an amux workspace

Status: normative. Owner request, 2026-12-24: "how do u organize an amux workspace around
groups, workers, schedulers, board/board gates, etc." Parent: `VISION.md` (A1, A2, A3, A8,
A9, A10, A14). The planner behind New worker and Describe what you want reads this file
(`crates/amux-server/src/api/workspace_plan.rs`), and the eval in
`tests/workspace-eval/` scores plans against the rule ids below. Results:
[workspace-organization-eval.md](workspace-organization-eval.md).

Each rule has an id (WS-n) so a plan, a review or an eval can cite it. Where a rule rests on
something the server enforces, the code is named beside it. A rule that only lives here is
advice; a rule with a refusal code is a check.

## The primitives

amux has eight primitives (VISION A1): workers, board, messages, schedules, files, groups,
memories and environment. Everything a workspace needs is configuration of these.

**WS-1. A plan names only the eight primitives.** A request that seems to need something else
(a "pipeline", an "agent team", a "bot") is expressed as workers, groups, schedules and cards.
Apps (`amux publish`) are a surface over the same primitives, used only when someone asks for an
app with a backend (WS-26).

## Workers

A worker is a long-lived agent with a name, a directory, a description, groups, a type and its
own environment (`POST /api/sessions`: `name`, `dir`, `desc`, `tags`, `worker_type`,
`provider`, `model`, `prompt`, `isolated`).

**WS-2. One worker per lane of ownership.** A lane is a standing area of responsibility: a
repo, an inbox, a queue, a domain whose decisions one worker owns. Give each lane exactly one
worker, and do not split a lane across workers or merge two lanes into one. Do not create a
worker per task: tasks are cards on the lane's board (WS-17). When a worker needs more hands it
uses its own subagents; amux does not add a second worker for that (VISION A2).

**WS-3. A permanent worker fits recurring or owned work.** Create one when the work recurs, has
a schedule, owns a queue or a repo, or needs groups, board cards or memory. Its `desc` says what
it owns in one line, because routing (`api/intent.rs`) judges by description.

**WS-4. A Home Work item fits one-off, bounded work.** `amux work "<task>"` (or
`POST /api/work {text}`, MCP tool `work`) starts an isolated terminal in a scratch folder with no
schedules, groups, board or description (`api/work.rs`). It shows under Home > Work and is
archived after `AMUX_WORK_IDLE_MINUTES` idle when that is set (30 when a worker started it; opt-in for the owner's, which stay up by default), keeping its conversation. A one-off
migration, a single report, a single investigation is Work. If it turns out to recur, promote it
(`POST /api/work/<name>/promote`). A Work item never carries a schedule or a group: those need a
permanent worker.

**WS-5. Reuse before you create.** When an existing worker already owns the lane, send the
request to it (`POST /api/sessions/<name>/send`) and create nothing.

**WS-6. Type and directory follow the work.** `worker_type: chat` runs headless turns with no
terminal and suits drafting, triage and research with no repo. `coding` gets a terminal and
suits a repo; its `dir` is the repo it owns. A directory the host does not have is never
invented (the planner drops it and reports `invented_dir`).

**WS-25. Isolate only an owner-only lane.** An isolated worker (`isolated`, A9) gets the raw
CLI: no routed messages, no peer messages and no board unless the owner turns one on. Its own
schedules still deliver. A lane that peers hand work to, that sits in a group with other workers,
or that works a board queue is not isolated.

## Groups

A group is a set of workers that share a domain. It exists by tagging workers (`CC_TAGS`,
`tags` on create); the list is derived, never stored (`api/groups.rs`). Its config
(`/api/groups/<name>/config`: department, goal, kpis) and its scoped env, rules and memory hang
off the name.

**WS-7. One group per domain, two at most per worker.** Group workers that need to talk to each
other or share rules: GTM, support, infra. Messaging reach is shared membership: a worker
messages workers it shares a group with, and no one else (`api/worker_messaging.rs`,
`worker_group_boundary`). A worker sits in one group, two at most (the planner keeps two). A
single worker with no peers needs no group.

**WS-8. Open a group only for intake.** A group is closed by default. Set
`AMUX_GROUP_OPEN_INBOUND=1` in the group's own env (`PUT /api/scope {level: group, capability:
env}`) when any worker must be able to hand it work, such as a support queue or an ops desk.
The opening is one-way: its members still message only their own groups.

**WS-9. Put shared rules where they are true.** Memory and rules have three scopes: global
(`~/.amux/memory/_global`), group (`memory/tags/<group>.md`, `.rules.md`) and worker
(`memory/<worker>.md`). Env resolves worker, then group, then global, and
`~/.amux/server.env` wins over all of them (`api/scope.rs`). A rule for every GTM worker is
group scope; a rule for one lane is worker scope. One source per fact (A10).

## Schedules

A schedule runs on a cadence (`POST /api/schedules`: `title`, `session`, `command`, `kind`,
`schedule_expr` or `once`, `when`, `until`, `after`, `max_runs`, `trigger_cooldown`).
The server states the practices below on every create and edit (`practice_notes`,
`api/schedules.rs`).

**WS-10. `kind: shell` unless the fire needs judgment.** A shell schedule runs its command
directly: no model, no cost. `kind: tmux` (the default) delivers the command to a worker as a
prompt and costs a full model turn each fire (about $6 measured in AF-216). A script, a curl, a
health probe is shell.

**WS-11. A frequent model schedule has a `when` gate.** A `tmux` schedule that fires more than
about 4 times a day (`MODEL_FIRES_ADVICE_PER_DAY`) sets `when`: a shell command that exits 0
only when there is something to do. A failed check skips the fire for free. `when` is refused
on a shell schedule (`when_on_shell`): a shell command tests its own condition.

**WS-12. A check that needs a model only on failure is shell.** "Costs nothing unless it fails"
is a shell schedule whose command exits non-zero, alerts, or wakes the owning worker only when
the check fails. It is never a `tmux` schedule running the check every time.

**WS-13. Bound what is temporary.** A follow-up is `once` (exclusive with `schedule_expr`). A
check that ends sets `until` or `max_runs`. A test schedule is created bounded.

**WS-14. Space event-fired wakes.** A schedule a watcher fires with Run now sets
`trigger_cooldown` (for example 3600): above 120 s, Run nows inside the window coalesce into
one fire.

**WS-15. Keep the command short.** The command is re-sent every fire. Standing rules go in the
worker's memory or repo, and the command points at them.

**WS-16. A schedule belongs to a permanent worker.** Its `session` is a permanent worker in the
plan or one that exists. A schedule on a Work item or a missing worker sends its output to
nobody. When a lane is retired, its schedules move or go with it.

## Board

**WS-17. One card per unit of work, typed.** A card is something that can be honestly done or
not done. Its `type` is one of `code`, `escalation`, `blocker`, `investigation`, `ops`,
`research`, `chore`, `doc`, `tripwire`, `watch`, `epic`, `decision`
(`db/board_store.rs KNOWN_TYPES`); an unknown type falls to the strictest gate. Cards meant to
be worked go in `todo`, which board-drive dispatches; `backlog` is not dispatched unless
`AMUX_DISPATCH_BACKLOG_WHEN_IDLE=1`. Seed a new lane with the first cards of its work; a
recurring duty is a schedule, not a card per occurrence.

**WS-18. Done carries evidence; verified is proof in production.** A move to `done` or
`verified` needs `evidence`: a command and its result, a path, a URL, a sha, or
`none: <reason>` (`done_requires_evidence`). `verified` also acknowledges its gate criterion by
criterion (`verified_requires_gate_checked`).

**WS-19. `needsyou` is only the owner's boundary.** A card parks in `needsyou` only for money
(`budget`), anyone outside the company (`customer_outbound`), production data, an irreversible
action beyond the lane, or a credential only the owner holds, and it carries a typed ask
(`ask_type`, `ask_question`, `ask_unblocks`; refused otherwise with
`needsyou_requires_typed_ask`). Everything else the worker decides and reports (A3).

**WS-20. Outbound to people outside is drafted and held.** Email, DMs and posts to customers or
strangers go through the amux email or outbound API and are held for the owner's approval
(`/api/email/approvals`, `/api/outbound`). A plan marks such a step `held_for_owner` and never
schedules an autonomous send.

**WS-21. A request to spend money is asked, not planned.** Spending, paid infrastructure or a
quota that bills is the owner's (A3). The planner answers with one question naming the amount and
what it unblocks. Card payments go only through `amux order` under the owner's limits.

**WS-22. Ask one question when the request is ambiguous.** When the request does not say what
outcome is wanted, the planner asks one direct question instead of inventing a structure. A
request that is clear but small gets the smallest fit (a Work item or a send).

## Goals, connectors, boundaries and apps

**WS-23. A long goal sits on the owning worker with a checker.** A multi-day goal is a `/goal`
on the worker that owns it, with `AMUX_GOAL_CHECK` naming a command that decides "met"
(`runtime_jobs/goal_keeper.rs`). A large multi-worker goal uses the big-goal skill: a plan file,
one checker per owner, and an hourly coordinator schedule.

**WS-24. Outside systems come through connectors and boundaries.** A worker that needs Gmail,
Slack, a CRM or a cloud console uses its connector (`/api/connectors`, credentials in
`server.env`, never in a prompt). The rules in `boundaries.toml` (payments, email, scheduling,
resources) reach every non-isolated worker at launch; a plan does not restate them.

**WS-26. Publish an app only when one is asked for.** `amux publish` hosts an app with a
backend. A report, a page or a doc is a file in the repo.

**WS-27. Every turn amux starts earns it.** No schedule, nudge or wake that only polls (ethos
rule 9). Prefer an event (a `when` gate, a watcher with a cooldown) to a timer.

## The plan the describe flow returns

New worker and Describe what you want are one flow (`openOutcome` in `app.js`). It sends the
request to `POST /api/workspace/plan`, which returns a plan in these terms:

| Field | Meaning | Rules |
|---|---|---|
| `decision` | `plan`, `send` (an existing worker owns it), `ask` (one question first) | WS-5, WS-21, WS-22 |
| `workers[]` | `kind: worker` (permanent) or `kind: work` (Home Work), with name, desc, dir, groups, type | WS-2 to WS-6 |
| `groups[]` | name, purpose, `open` | WS-7, WS-8 |
| `schedules[]` | worker, title, `kind`, `schedule_expr` or `once`, `when`, `until`, `max_runs`, `trigger_cooldown`, command | WS-10 to WS-16 |
| `cards[]` | worker, title, `type`, status | WS-17, WS-19 |
| `held_for_owner[]` | steps that wait on the owner's approval (outbound, money) | WS-19, WS-20, WS-21 |
| `rules[]` | the WS ids the plan relied on | |
| `corrections[]` | what the server's checks changed or flagged, each with its WS id | |

Nothing is created until the person presses Apply. Apply calls the existing endpoints:
`POST /api/work`, `POST /api/sessions`, `PUT /api/scope` (open groups), `POST /api/schedules`
and `POST /api/board`. A plan of one permanent worker can be opened in the full New worker form
instead, for every setting that form has.
