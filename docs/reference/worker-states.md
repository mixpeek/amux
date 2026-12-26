# Worker states and idle stop

What each state means, what it costs, what wakes it, and when amux stops a
worker by itself. Measured on a 32 GB Mac with 47 workers, 2026-12-20.

## The five states

Every badge, filter, group and list shows one of these, with the detail after it
("Working · usage limit"). `_workerState` in `app.js` decides it.

| State | Means | Leaves the list |
|---|---|---|
| **Needs you** | it cannot go on without you: a question, an approval, an error, a failed start | no, sorts first |
| **Working** | busy, or waiting on a job, a land or a usage limit | no |
| **Idle** | a named worker with nothing to do | no |
| **Done** | a scratch worker whose one job is over | once it closes; "See all" and search keep it, and a message reopens it |
| **Paused** | you put it on hold | no, until you Resume it |

"Closed" after a state means nothing is running, so it uses no CPU or memory. A
scratch worker closes when it has been idle for `AMUX_WORK_IDLE_MINUTES` (off
until set). One that asked you something, has a job or a land under way, or has
commits that are not on main, such as a refused land, stays open.

A release that failed its checks is **Refused** in Pipelines, so it is not
confused with a worker.

## What runs behind each state

| State | Processes | Memory | Conversation | What wakes it | Dashboard shows |
|---|---|---|---|---|---|
| **Working** | Claude, its MCP servers, tools, jobs | median 375 MiB, 13 GB with dev servers | live | n/a | working, background job, retrying |
| **Idle**: the turn ended and nothing runs | Claude and its MCP servers | median 131 MiB (87 to 403) | live | any message, schedule or board work | idle |
| **Waiting, blocked, rate limited, error** | as idle | as idle | live | your answer, or the reset | needs you, or working for a usage limit |
| **Stopped, idle**: amux stopped it | none, no terminal | 0 | kept on disk | any message, schedule, board work, Start | idle · closed (or closed, low memory) |
| **Stopped**: you pressed Stop | an empty shell | about 4 MiB | kept | your message or board work and boot recovery hold | idle · closed |
| **Paused** | an empty shell | about 4 MiB | kept | Resume only; messages wait | paused section |
| **Archived** | none, no terminal | 0 | kept | Wake only | archived section |
| **Expired**: its record was retired | none | 0 | kept | Resume | expired section |

There is no "parked" worker state; parked describes a board card. "Starting"
and "pause incomplete" are the steps between the states above.

**How idle is detected.** The agent's own report that its turn ended (Claude's
Stop hook, Codex's session log) decides. It is overruled by evidence of work: a
running background job, a live subagent, a tool child, or a terminal that is
visibly generating. A terminal read alone may show "idle" but automation does
not act on it unless it recognises an empty prompt.

## Stop, Pause and Archive

- **Stop** ends the process. A message brings it back.
- **Pause** stops the work and holds messages until Resume. The menu offers it
  only where there is work to pause.
- **Archive** retires the worker: it stops it, closes its terminal, pauses its
  schedules, and marks its open cards discarded and archived. Wake restores the
  cards; its schedules stay paused until you turn them on. Pinned workers refuse
  it.

Idle stop never archives or pauses anything. An idle-stopped worker stays in the
normal list with its cards, schedules and groups untouched, and can be archived
on its own or in bulk like any other stopped worker.

## Idle stop

Idle stop is off by default: amux stops no worker by itself until you set
`AMUX_IDLE_STOP_MIN` for a worker, a group or everywhere in the Scope tab
(`30` is a reasonable value). Only the owner stops workers, and this switch is
how he hands that to amux.

Where it is on, once a minute amux stops workers whose turn ended more than
`AMUX_IDLE_STOP_MIN` minutes ago. The next message or Start resumes the same
conversation in full.

**When memory is short** it also stops the longest-idle workers early, one at a
time, until a new worker can start. This reaches only workers whose
`AMUX_IDLE_STOP_MIN` is on; with the switch off everywhere, memory pressure
stops nothing. Short means the kernel cannot free
`AMUX_IDLE_STOP_MEM_PCT` percent of memory, or amux would refuse a start. That is
not the "used" figure a system monitor shows, which includes the file cache and
averaged 96.5% on this Mac while the kernel reported normal pressure.

A worker is **left running** when it is:

- an orchestrator (`orchestrators` in `boundaries.toml`, or `AMUX_ORCHESTRATOR=1`)
- pinned (**Pin to top** in its menu), or isolated
- holding a current task lease (a card marked doing is not enough), a background job, a subagent, an open browser or a wake-up it set itself
- about to receive a queued message, open on a screen, or holding unsent text
- on a conversation amux cannot confirm is saved

`GET /api/idle-workers` lists every running worker with its idle time and what
holds it.

## Settings

| Setting | Default | Where |
|---|---|---|
| `AMUX_IDLE_STOP_MIN` | `0`: never stops it; set minutes (e.g. `30`) to turn it on | worker, group or everywhere |
| `AMUX_IDLE_STOP_MEM_PCT` | `90`; `0` turns off the early stop. Applies only where `AMUX_IDLE_STOP_MIN` is on | `server.env` |
| `AMUX_IDLE_STOP_PRESSURE_MIN` | `5` minutes idle before an early stop | `server.env` |
| `AMUX_START_MEM_GATE` | `1`; `0` starts workers whatever the memory | `server.env` |
| `AMUX_MEM_SWAP_DENY_MB` | `8192`: swap at which starts are refused, if it is growing or pressure is raised | `server.env` |

## Claude's animations

amux starts Claude workers with Claude's own `prefersReducedMotion` setting, so
seasonal effects such as the December snow, and spinner frames, hold still. They
repaint the pane constantly and can cover a new worker's prompt. `AMUX_CLAUDE_REDUCED_MOTION=0` (worker, group or everywhere) leaves
them on. It applies at the next start, never to Claude outside amux, and not to a
worker whose own flags pass `--settings`.

## When a worker does not start

Start, Resume and Wake are refused when the machine is out of memory. The
message says so and offers to stop the longest-idle workers, or to start anyway.
That offer is your choice, so it works whether or not idle stop is on.
A launch that fails later shows **needs you · start failed** on the worker with the reason.

"Too many open files" is the terminal server's limit, not memory. Each worker
holds two files in tmux, and a tmux server started by launchd allowed 256, about
125 workers. The server now asks for 10,240, which takes effect when the tmux
server is next created, for example after a reboot.
