# Live together: one real-time layer for Apps, Draw and typing

Owner, 2026-12-14: the Apps redesign must be real-time collaborative and show several
people and workers working together. "We may need a multiplayer server like Yjs", and
whatever we do should also serve Draw, the "is typing" indicator in the message box, and
anything else that is real-time.

## Decision

**No second server.** amux already has one: realtime rooms (`docs/design/realtime-rooms.md`,
`api/rt.rs`). It runs one WebSocket per tab, with an SSE-and-POST fallback, and provides:

- rooms that admit callers by the API's own permission checks;
- ordered ops with gap detection and snapshot resync;
- presence, with identities stamped by the server;
- a saver role that hands off when its holder leaves;
- bounded queues;
- `/api/debug/rt`.

Draw runs on it today at p95 17 to 26 ms. A Yjs server (y-websocket, Hocuspocus) would
duplicate all of that, add a second socket and auth path, and leave Draw and typing on the
first one. That is the ninth thing CLAUDE.md says not to add.

**Yjs where a merge is needed, carried over rooms.** The shared notes on an app are the
one place two people edit the same structure at once: add, reply, edit text, resolve. A
`Y.Doc` makes that merge correct without a rule of our own. Yjs is a client library, so its
updates travel as room `op`s, the same way Draw's element deltas do, and a late joiner's
sync is the room's `snapshot`. Draw keeps Excalidraw's own merge rule, and presence needs
no CRDT.

## What each surface uses

| Surface | Room | Shared state | Presence |
|---|---|---|---|
| App annotate (new) | `app:<slug>` | Y.Doc: notes (pin or area, element, text, replies, state) | cursor, current tool, "typing a note", the note a worker is on |
| Draw (today) | `file:<path>` | Excalidraw elements, unchanged | cursors, unchanged |
| Message box "is typing" | `worker:<name>` | none | "Doron is typing", and a worker composing a reply |
| Board card, later | `card:<id>` | none at first | who has the card open |

One client component draws presence everywhere: the avatar row (a worker is a square with
its initials), labelled cursors, and "is typing" lines. Draw switches to it, so a person and
a worker look the same on every surface.

## Workers as participants

A worker joins a room through the API with its own verified identity, so it can't claim to
be someone else. In an app room it:

- sets presence to the note it is working on;
- posts replies and state changes (worked on, fixed in vN) as Y.Doc updates through a small
  server endpoint;
- triggers a `reload` op when it saves a new version, so every open preview refreshes.

Sending notes stays what it is today: one message to the worker that built the app, carrying
each note's element, screenshot, address and version, through the messages primitive and its
receipts. The room shows the send live. The message is the durable request.

## Durability

Rooms stay in memory, and the truth lives elsewhere:

- **Notes:** the room's saver writes the Y.Doc state to the app's own store,
  `~/.amux/apps/<slug>/notes.ydoc`, plus a JSON copy for search, debounced and on leave. A
  deploy then loses nothing: clients rejoin and the saver reloads from disk.
- **Draw:** keeps saving the file.
- **Typing:** stays ephemeral.

## Addresses (from the same request)

| Prefix | What | Example |
|---|---|---|
| `/i/<slug>` | app inside amux, signed in | `/i/pricing-redesign` |
| `/a/<slug>` | app for anyone with the link | `/a/prospect-lookup` |
| `/f/<slug>` | a file shared outside amux | `/f/q4-deck` |

Slugs are unique per server: lowercase letters, numbers and dashes, checked as you type.
Renaming keeps the old address working and forwards it. The existing `/app/<hex>`, `/pub/<id>`
and `/pages/<name>` addresses keep working and forward to the new ones.

## How it will be tested

- Two browser contexts plus a worker client in one e2e. Each sees the others' cursors and
  notes within 150 ms (p95, CI budget). Concurrent edits to one note converge. A deploy
  mid-session loses no notes.
- Draw's existing realtime spec keeps passing on the shared presence component.
- "Is typing" works over rooms, and falls back to today's SSE event when the socket can't open.
- `/api/debug/rt` reports the new room kinds.
