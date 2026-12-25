# Background operations

How amux runs, retries and shows work that goes on after the press that started it. Owner,
2026-12-25: "audit every asynchronous action ... automatic retries across everything ... a
standardized set of components and backend aspects ... tied into our core multiplayer server."

Server: `crates/amux-server/src/api/ops.rs`. Page: `static/state/ops.mjs`, `static/state/retry.mjs` and
the "Background operations" section at the end of `app.js`. Tests: `api/ops_tests.rs`,
`e2e/background-ops.test.mjs`, `e2e/background-ops.spec.ts`.

## What the audit found

A press was already covered: busy, outcome and toast (`state/feedback.mjs`), a receipt
(`api/interactions.rs`), and the outbox for changes made offline. Work that outlived its request was not.

| Found | What a person saw | Now |
| --- | --- | --- |
| Starting a box ran inside its request and died with it. The outbox also gave up at 15 s and sent it again | A reload could end a box half made; a slow one could be made twice, and billed | `box.up`: runs on the server, once, never replayed |
| A model download ran inside its request, under a client that stops at 10 minutes | Closing the tab ended it; a big model could never finish | `model.pull`: progress, 5 tries, goes on after a restart |
| App installs lived in two maps in memory | A restart forgot them; no retry | `tool.install` |
| A worker that failed to start or come back from a restart was a log line and an event no page read | It looked as if it was still starting | `worker.start`, with Retry |
| A 202 was read as "Outcome unknown" after 2 minutes. 123 social posts in 3 days had receipts that never ended | A warning about something that worked | The operation ends the receipt; a queued post says it is queued |
| Notebook runs, disk scans, folder moves, media preparation and notetakers each had a poller, or nothing, outside their own tab | Nothing, once you left the tab | They report here |
| Running a command on a box could be sent up to five times | The same shell command twice | Never queued |

Every detached task in the API, with its class and why: `docs/ux/async-actions-audit.md`.

## The parts

- **A row** in `_amux_ops`: kind, key, title, phase (`queued`, `running`, `waiting`, `applied`, `failed`,
  `cancelled`), progress, attempt, error, who started it and from which press.
- **A kind** in `ops::KINDS`: how many tries, how long one may take, what a restart does to it, and what
  runs it. One live operation per kind and key: asking twice joins the first.
- **`ops:all`**, a realtime room (`realtime-rooms.md`). The server alone writes to it. A page joins it at load,
  reads `GET /api/ops` when it has joined, and then hears every change, so a phone and a desk show the same
  thing. A member who may see only some workers cannot join; they read their own rows from `GET /api/ops`.
- **On the page:** "In the background" in Notifications, a moving line under the bell while something runs, its
  badge for a failure nobody has looked at, and `data-op="<kind>:<key>"` on any element to show that operation
  in place. The device that started it also gets a toast when it ends.

| Route | |
| --- | --- |
| `GET /api/ops` | What is going, then the newest that ended |
| `GET /api/ops/{id}` | One |
| `POST /api/ops/{id}/retry`, `/cancel` | The owner, or whoever started it |
| `GET /api/debug/ops` | Per kind: how many, failed, retried, longest |

## Every gesture

A press shows on its control (`state/feedback.mjs`). Owner, 2026-12-25: "every interaction should have some
kind of feedback", on desktop and phone. The press layer saw clicks, changes and submits only, so:

- Enter in a field is a press of that field.
- A write from a shortcut, a swipe, a drop or a paste has no control. While it runs, a 2 px bar moves at the
  top of the screen (a press shows there too), and a failure is a toast with the server's reason.
- The simple Home has no bell. There the bar moves while an operation runs, and a failure floats at the top
  right with its Retry until it is hidden. Cancel needs a screen with the bell.

A write the page makes by itself (a draft, a typing notice) carries `_background: true` and shows nothing.

## What waits on the device

Owner, 2026-12-25: "inclusive of all offline/retry". The same list shows what this device still has to send:
changes and messages in the outbox, uploads, dictation, recordings, drafts, and the lost connection itself.
Each queue keeps its own store, retries and rules. `state/here.mjs` turns an item into a row and the row's Try now,
Retry or Discard calls that queue's own function (`_hereRows`, `_hereAct`). A send that is over in 3 s is not
shown. These rows are this device's alone and never go to the room: another device cannot send them.

On the simple Home, where the connection pill is hidden too, a lost connection floats until it is hidden.

## Adding one

The server runs it: add a `Kind` with a `run` function, and answer the request with `ops::start_response`.
Return `Fail::Retry` for what may pass (a dropped connection, a busy service) and `Fail::Final` for what will
not (no such model). Call `ctx.progress` as often as you like.

It already has a durable job: call `ops::report` (or `report_soon` from async code) when it starts, moves and
ends, and add its kind with `reported(...)`.

On the page: `await runOp(url, init)` starts it and waits for the end. Put `data-op` where it should show. No
poller, no "still running" toast.

`scripts/async-audit.mjs --check` (in `spa-lint.sh` and CI) refuses a new detached task in the API that is
not in `scripts/async-audit.json`.

## What is retried, and what is not

| | Retried | When not |
| --- | --- | --- |
| An operation | 5 s, 20 s, 80 s, then every 5 min, spread by up to a fifth, up to its kind's tries | `Fail::Final`, or a kind with one try |
| An operation cut off by a restart | Run again, and the cut does not use up a try (10 at most) | `box.up`: it says so and waits for a person |
| A read someone pressed for | Twice, on a dropped connection or 502/503/504 | 10 a minute per page, or offline. A poll's next tick is its retry |
| A change the outbox holds | Until the server has it (`_outboxFetch`) | |
| A change it may not hold | Once, when the server says it never got the first one | Any other answer: it may have happened. Keystrokes and page actions, never |
| Email, messages, social posts | Their own senders, only when nothing went out | "It may have been sent" is a person's to check |

The rule behind the last column: a retry must be harmless. When amux cannot tell whether something that costs
money or reaches a person happened, it stops and says what to check.

## Limits

- Retry in Notifications is offered only for kinds with a `run` function. The others say where to go.
- Finished rows are kept for a day, failed ones for two weeks.
