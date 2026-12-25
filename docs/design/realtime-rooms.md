# Realtime rooms

A small multiplayer protocol any amux feature can use: open the same thing in
two tabs (or on two devices) and see each other's changes as they happen. The
Draw tab is the first adopter: one person draws, the other watches the stroke
appear at frame rate.

Server: `crates/amux-server/src/api/rt.rs`. Client: the "Realtime rooms" and
"Draw adapter for realtime rooms" sections at the end of
`crates/amux-dashboard/static/app.js`. Tests: the `api::rt` unit tests,
`crates/amux-server/tests/rt_rooms.rs` (real sockets) and
`e2e/draw-realtime.spec.ts`.

## Shape

- **Transport.** One WebSocket per browser tab at `GET /api/rt`, on the same
  origin, TLS and auth as the rest of the API (the bearer rides `?_token=` the
  way EventSource URLs do). It multiplexes any number of rooms.
- **Fallback.** If the socket never opens (a proxy that refuses upgrades), the
  tab switches to `GET /api/rt/events` (SSE, server to client) plus
  `POST /api/rt/send` (`{cid, msgs: [...]}`, batched every ~30 ms). Same hub,
  same messages, same guarantees. Measured on this host the fallback held
  p95 under 30 ms; the cost is a POST per batch instead of a frame.
- **Rooms** are keyed by resource:
  - `file:<absolute path>`: the server resolves the path the way the file API
    does, so two spellings of one file share a room.
  - `doc:<name>`: a Yjs document with no file behind it, such as an app's
    shared notes (the Apps tab uses `doc:apps.<id>`, one Y.Map of notes).
    Names are letters, digits, `.`, `_`, `-` and `:`.
  - `worker:<name>`: who has a worker open. The open worker view joins it and
    shows who else is there by the composer; the server mirrors
    `POST /api/sessions/<name>/typing` into it as presence from `server`
    (`data.typing`, `data.ttl_ms`), beside the SSE `typing` event it already
    sends. A scoped member may join only a worker their scope allows. It also
    carries the worker's screen and the message being written to it (below).
  - `ops:all`: background operations (`background-operations.md`). Only the
    server writes, as `state` messages; it has no member list, and a page reads
    `GET /api/ops` when it joins. A scoped member may not join.
  - `card:<id>` is the intended next kind: add a branch to `normalize_room`
    and `room_access`.

## Messages

Client to server (`t` is the type):

| `t` | Fields | Notes |
|---|---|---|
| `join` | `room` | Read permission required. |
| `leave` | `room` | |
| `op` | `room`, `data`, optional `ck`, `id` | Write permission required. `data` is opaque to the server. |
| `presence` | `room`, `data` | Cursor, selection, anything ephemeral. |
| `snapshot_request` | `room`, `why` | Sent on a detected gap. |
| `snapshot` | `room`, `for`, `data` | A writer answering a request for client `for`. |
| `y` | `room`, `u` (base64 Yjs update v1), optional `id` | Write permission required. The server applies it to its own copy of the room's doc, then relays it. |
| `y_sync` | `room`, optional `sv` (base64 state vector) | Asks the server for its doc, or for only what a client holding `sv` lacks. |
| `screen` | `room`, `on` | In a `worker:` room: start or stop getting its screen. |
| `stats` | `lat_p50`, `lat_p95`, `fps` | Client-measured, every 10 s, feeds `/api/debug/rt`. |
| `ping` | | |

Server to client (`type`):

| `type` | Fields | Notes |
|---|---|---|
| `hello` | `cid`, `actor`, `label`, `color`, `transport`, `protocol` | First message on every connection. |
| `joined` | `room`, `asked`, `seq`, `you`, `can_write`, `peers` | `room` is the resolved key; `asked` is what the client sent. |
| `members` | `room`, `members[]`, `saver`, `seq` | State message: the newest replaces any queued one. |
| `op` | `room`, `seq`, `prev`, `from`, `data` | Never echoed to the sender. |
| `ack` | `room`, `seq`, `id` | To the sender of an op or `y`. |
| `y` | `room`, `seq`, `prev`, `from`, `u` | Another member's update, ordered like an op. `from.actor` is `server` for a change read from disk. |
| `y_state` | `room`, `u`, `sv` | The server's doc (the whole doc, or a diff for `y_sync` with `sv`) and its state vector. Sent on every join. |
| `presence` | `room`, `from`, `data` | |
| `state` | `room`, `key`, `data` | Published by the server alone. The newest for `key` replaces a queued one. |
| `snapshot_request` | `room`, `for`, `why` | Sent to one writer peer, the saver first. |
| `snapshot` | `room`, `source` (`peer` or `disk`), `base`, `from`, `data` | `disk` means nobody else holds it: the file is the truth. |
| `screen` | `room`, `live`, `etag`, `frame` | The worker's screen, whole. `frame` and `etag` are what `GET /peek?live=1&notrim=1` answers. `live: false`: this terminal cannot be watched, ask for it. |
| `gap` | `room` | The server dropped ops for this client; resync. |
| `error` | `room`, `code`, `error` | `forbidden`, `read_only`, `not_joined`, `bad_room`, ... |

`from` is always `{cid, actor, label, color}` written by the server. Any
identity a client puts in its own message is ignored: the actor comes from the
same verified headers as everything else (`typing::actor`).

## Guarantees

- **Order.** Every op in a room gets the next `seq`. Each recipient also gets
  `prev`, the seq of the previous op it was due in that room. If `prev` does
  not match the last seq the client saw, something was lost: it applies the op
  anyway and asks a peer for a snapshot.
- **Bounded queues.** Each client's outbound queue is bounded. A message with a
  coalesce key (`presence` per sender, `members`, `ack`, and any op that sets
  `ck`) replaces an older queued one with the same key, and the `prev` chain is
  spliced so a superseded op never reads as a gap. Past the hard cap (2048
  messages or 24 MB) the oldest ops are dropped, never the newest, and the
  client is sent `gap` so it resyncs. A stalled real socket received 7 of 2500
  keyed ops in `rt_rooms.rs`, ending on the newest.
- **Saver.** The first writer to join a room is its saver; when it leaves or
  disconnects the role passes to the next writer in join order and `members`
  announces it. Only the saver writes the file. Alone in a room you are the
  saver, so solo behaviour is unchanged.
- **Permission.** Join needs read access under the file API's rules
  (`fs::is_path_allowed`, plus a scoped member's worker folders). Ops and
  snapshots need write access: not a dangerous-write target, and not a scoped
  (non-global) member, who can watch but not change.
- **Late joiners** load the file from disk and get a snapshot from a writer
  peer; the joiner also re-offers what it holds, and the version rules decide.

## Yjs: the merge layer (owner, 2026-12-14)

The owner's direction: keep rooms as the transport (auth, ordering,
attribution, the SSE fallback) and use Yjs as the merge layer for everything
multiplayer, with the server holding the merged doc in yrs, the Rust Yjs port.
No Node y-websocket service. Server: `crates/amux-server/src/api/rt_y.rs`.
Client: `rtJoinY` in app.js, with Yjs from `vendor/yjs.js` (built by
`scripts/build-yjs.mjs`, cached for offline use).

- **The server's copy.** Every `y` update is applied to the room's yrs doc
  before it is relayed, so the server always holds the merged state. A joiner
  gets it in `y_state` immediately: it doesn't wait on a peer, and it works
  when nobody else is in the room.
- **Reconnect.** On every (re)join the client applies `y_state`, then sends
  `Y.encodeStateAsUpdate(doc, sv)`, the part of its doc the server lacks. Edits
  made offline merge on reconnect, and applying an update twice is a no-op, so
  nothing is lost or doubled.
- **Gaps.** A `y` whose `prev` doesn't match asks the server (`y_sync` with the
  client's state vector), not a peer.
- **Where docs live.**
  - `doc:<name>` rooms are saved to `<AMUX_HOME>/rt/docs/<name>.yjs`.
  - A `file:<path>.md` room's text `content` is the markdown file itself. The
    server fills it from disk on first use and writes the merged text back.
  - Any other room gets an in-memory doc the first time someone sends a `y` in
    it.

  Saves are debounced (700 ms) and forced when a room empties, so a deploy
  loses nothing written.
- **Edits through the API** (`docs/design/document-edits.md`): a worker's edit is applied to
  the room's doc by the server and relayed as a `y` whose `from` names the proven caller, with
  `on_behalf_of` when it acts for a person.
- **Disk changes.** When a markdown file changes on disk (a worker, another
  editor), the server merges that edit into the doc, keeping live edits
  elsewhere in it, and relays it as a `y` from `server`.
- **Offsets** are UTF-16 on both sides.
- **Observability.** `/api/debug/rt` adds `y_updates`, `y_saves`,
  `y_save_failures`, `y_disk_readbacks` and `y_docs`. Logs:
  `rt_y_save_failed`, `rt_y_load_failed` and `rt_y_disk_readback`.

Adopters: shared markdown files (the file viewer's editor, live whenever a
`.md` file is open for editing; its own autosave and follow-poll stand down
while the room is live). Next: the Apps redesign's shared notes (`doc:` rooms;
`docs/design/apps-redesign/realtime.md`), Draw, and the message box's
"is typing".

## Live screens

Owner, 2026-12-24: rmux made for "massive scale agent to agent and human multiplayer".
Server: `api/rt_screen.rs`. Page: `_screen*` in app.js.

An open worker used to ask for its screen two to four times a second, in every window, and
each request read the terminal again. Now rmux answers `wait-change <version> <ms>` when a
terminal has changed. One task per watched worker waits on that, reads the screen once, and
the room sends one text to every viewer.

- **Cost** follows what changes and never who watches: a quiet terminal sends nothing, and a
  second viewer costs one socket write. At most 20 screens a second per worker.
- **A slow viewer** has one screen queued, the newest (coalesce key `screen`).
- **The poll stays** as the safety net. The page asks every 10 s anyway and reports a screen it
  was not sent (`screen-push-missed`). A terminal in the old tmux server, a stopped one, or a
  dropped connection goes straight back to polling.
- **Hidden windows** ask for none.
- **Who** may watch is who may join the room, the same rule as `/peek`.

## Shared drafts

The message box of an open worker is the Yjs text `draft` in its room: start it on the laptop
and finish it on the phone, or write it with someone.

- **People only.** A worker joins a `worker:` room read-only, and is neither sent the draft nor
  allowed to change it (`is_person`). Text a worker put in the box would go out as the person
  who pressed Send.
- **Kept** as plain text in `<AMUX_HOME>/rt/drafts/<worker>.txt`, in a folder only this account
  can read. Sending or clearing it deletes the file. A rename moves it and a delete removes it; a
  name with no worker behind it has no shared draft.
- **This device's copy** (localStorage) is unchanged, so typing and sending never wait. At each
  join the page compares its copy, the server's, and the last text both had: the side that
  changed wins, and when both did, both edits are kept.
- **A new doc per join**, as for markdown files: the server rebuilds its doc from the text.

## What it is not

- **Not a store, for rooms without a doc.** Rooms live in process memory, like
  typing presence. A deploy drops every room; clients reconnect, rejoin and
  resync from a peer or from disk. Docs are saved as above.
- **Merging is Yjs's, where a room uses it.** For opaque `op`s the server
  merges nothing, and convergence is the adopter's job: for Draw that's
  Excalidraw's own rule (higher element `version` wins, `versionNonce` breaks
  ties).
- **Not the board.** The board's property is that every mutation is attributed
  and gated; rooms are for ephemeral, high-rate collaboration on a resource
  whose truth lives elsewhere.

## How Draw uses it

Draw stays on ops rather than a Y.Doc, deliberately: Excalidraw already merges
by element `version` (with `versionNonce` breaking ties), which is the same
last-writer-per-element merge a Y.Map of elements would give, and its live
freehand stroke needs per-frame point deltas a Yjs update would not make
cheaper. It shares the transport, presence and saver with every other room.

- Joins `file:<path>` when a drawing opens (or is created or renamed), leaves
  when the tab is left or another drawing opens.
- Each animation frame sends at most one op: elements whose `version` rose
  since they were last sent. A freehand stroke still being drawn is sent as
  append-only point deltas from index N, then as the whole element when it ends.
- Remote ops queue and apply once per frame through
  `reconcileElements(restoreElements(...))` and
  `updateScene({captureUpdate: CaptureUpdateAction.NEVER})`, so they never
  enter local undo.
- Cursors are Excalidraw `collaborators`; presence is sent at most every 30 ms
  and interpolated toward the newest position each frame.
- The saver autosaves and polls the file as before, then sends a `saved` op
  (its new ETag) and, when a worker rewrites the file on disk, a `reload` op
  with the new contents. Other tabs skip their own saves and polls and show
  "Live: <saver> saves this file".

## An app that records its edits

What an app with its own editor (a sheet, a deck, a canvas) sends and gets to edit with others
in `file:<path>`. No such app is connected yet. Markdown does all of this through Yjs.

**The app sends**, after `join`:
- `op` per change: `data` is the operation in the app's own terms, for the other copies to
  apply. Make it replayable, ordered by something it carries, and small. Set `ck` only when it
  is the whole state of one thing. For the edit record add
  `record: {kind, op}`: `kind` is the document kind (`sheet`, `slides`; not `text`), and `op` is
  what a reader of the record should see (up to 32 KB). Send `record` once per act of the
  person, not per animation frame.
- Undo as another `op` that reverses the app's **own** last operation. Never a saved copy of the
  whole document: that deletes what others did since.
- `presence` with `data.cursor`: the app's own place, such as `{cells: "B2:C4"}` or
  `{shape: "id"}`; `data.away: true` when the document is not in view.
- `snapshot` when asked for one, if the app has no Yjs doc on the server.

**The app gets** `members` (who is here; the saver writes the file), each `op` and `presence`
with `from` = `{cid, actor, label, color}`, `snapshot` for a late join, and `gap`. A name and
colour come from `from` or `members`, never from `data`. Drop a cursor when its `cid` leaves
`members`.

**amux keeps** `kind` and `op` as they came, unread, with secrets masked and content withheld
for credential files (`doc_edits.rs`; `GET /api/doc/edits`). It cannot say whose cell an
operation replaced: the app puts the old value in `op` if that matters.

**Who and access** are the server's: identity is what the connection proved, and access is the
file routes' own rules. A member whose access is one worker or group can watch and not send `op`.

## Adopting a room in a new feature

```js
const room = rtJoin('file:' + path, {
  onOp: m => apply(m.data),                      // someone else's change
  onPresence: m => showCursor(m.from, m.data),
  onSnapshotRequest: m => room.snapshot(m.for, currentState()),
  onSnapshot: m => { if (m.source === 'peer') replaceWith(m.data); },
  onMembers: m => setSaver(room.isSaver()),
});
room.op(change, { ck: 'el:' + id });            // ck only when the op is whole state for that key
room.presence({ x, y });
room.leave();
```

Keep ops idempotent and ordered by something the data carries (a version), so
that a replayed or reordered op is harmless.

## Observability

`GET /api/debug/rt` (behind the normal API auth; scoped members are refused) reports live rooms and clients, ops per
second, coalesced and dropped counts, saver hand-offs, resyncs, refusals,
screens watched and sent, the client-reported latency and fps percentiles, and the client beacons of kind
`rt` (`ws-failed`, `fallback`, `resync`, `reconnect`), with `measured` and
`n_considered`. Refusals log `verdict="rt_refused"`, overflow drops
`rt_queue_overflow_dropped`, and saver changes `rt_saver_handoff`.

## Measured (this branch, local host)

From `e2e/draw-realtime.spec.ts`, receiver side, a 180-frame stroke driven
one pointer move per animation frame:

| target | latency p50 | latency p95 | remote fps |
|---|---|---|---|
| desktop (Chromium) | 1-16 ms | 17-23 ms | 54-58 |
| mobile 375 (Chromium) | 16 ms | 17 ms | 60 |
| ios-safari (WebKit) | 16 ms | 26 ms | 60 |

Latency is measured from the sender's timestamp to the animation frame that
applied the update on the receiver, so it includes up to one frame of waiting.
The desktop budget (p95 under 50 ms, at least 50 fps) is asserted only on a
local desktop run; CI and the phone targets assert p95 under 150 ms and at
least 25 fps, because shared CI runners cannot promise frame timing.
