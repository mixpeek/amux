# Converse: capability issues and expectations

The owner's running list of what Converse (the voice mode that acts as a worker:
`ios/AmuxApp/Sources/ConverseBridge.swift`, `ConverseCore.swift`, and the page's
Converse view in `crates/amux-dashboard/static/app.js`) has to do. Each entry
names the expectation, when the owner set it, and how to check it. New entries
go at the bottom with the next number. An entry stays until the owner retires
it; record status changes under the entry instead of deleting it.

## 1. Offline and spotty networks

Set by the owner, 2026-12-12 (MSG-144749, MSG-144754).

- Converse keeps working when the connection drops and when it comes back.
- Nothing said is lost, and nothing is sent or transcribed twice.
- Transcription (conversion) and the steps around it pick up safely after a
  reconnect: audio taken while offline is queued and processed once.

How to verify: in the iOS simulator and in the e2e suite, take audio with no
network, cut the connection mid-turn, restore it, and confirm every utterance
is processed exactly once and the queue drains.

Status: open.

## 2. A dedicated Converse sidecar is the default target

Set by the owner, 2026-12-12 (MSG-144754).

- By default Converse talks to its own sidecar, separate from the worker's chat
  and its terminal.
- Converse sends to the terminal or to chat only when the owner asks for that,
  never on its own.
- Converse keeps a log of every interaction.

How to verify: start Converse on a worker and confirm nothing reaches the
terminal or chat until the owner asks; confirm each exchange appears in the
Converse log.

Status: open.

## 3. Without a board, an internal ledger

Set by the owner, 2026-12-12 (17:49, and restated the same evening).

- An isolated worker, or a worker whose board is off, cannot track issues as
  board cards. Until such workers get a board path, Converse issues are tracked
  in this file, and Converse uses worker-scoped APIs where they exist.
- Prefer amux primitives (files, schedules, messages, memories) over anything new.

How to verify: an isolated worker can record and read a Converse issue with no
board call, and the record is a file in the repo.

Status: in use (this file).

## 4. Every worker capability, as chat has

Set by the owner, 2026-12-12.

- Converse can use any worker-scoped capability chat can: peek, dictation,
  schedules, the terminal, tasks and the like.
- Converse can make every tool call the worker can make.

How to verify: from Converse, peek a worker, start a dictation, create and
list a schedule, send to the terminal on request, and read the worker's tasks;
each succeeds and is logged.

Status: open.

## 5. The live output comes first

Set by the owner, 2026-12-12.

- The Converse screen gives most of its space to the real-time output of what
  Converse is capturing and sending.
- That output is rich and streams fast.
- The toggle between transcript and log stays.

How to verify: during a Converse run the live output updates as speech and
actions happen, with no visible lag, on a 375 px phone and a desktop.

Status: open.

## 6. Search and history

Set by the owner, 2026-12-12.

- Search across everything Converse has captured and sent.
- Previous runs, listed by date, for each worker.

How to verify: a phrase from a past run is found by search, and that run opens
from the worker's history by its date.

Status: open.

## 7. A global Converse page

Set by the owner, 2026-12-12.

- One page lists every Converse run across all workers.

How to verify: runs from two workers both appear on the page, newest first,
and each opens.

Status: open.

## 8. A robust peek

Set by the owner, 2026-12-12.

- Converse can view a worker's peek.
- The peek API returns everything peek shows, the same way over HTTP, MCP and
  any other surface, and its answer is easy to follow.

How to verify: the same peek read over HTTP and over MCP returns the same
content, and the response says how much it holds (lines, whether it is the
current screen only).

Status: open.
