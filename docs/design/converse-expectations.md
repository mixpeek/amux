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
