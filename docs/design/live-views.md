# Live views

Owner, 2026-12-08 (MSG-133820), on the Outbound tab: "Make it so all screens
real time update. For example this should update without me refreshing."

This page is the checklist for that. Every view is listed with what it shows,
how it refreshed before this change, how it refreshes now, and the server writes
that change it. A new view adds a row here and, if its data has a server write
path, a line in each of the two places below.

## The mechanism

One signal, one client registry.

**Server.** A view's data changes when a table behind it is written. The store
has one writer connection, and it carries an SQLite update hook
(`install_live_view_hook` in `crates/amux-server/src/db/mod.rs`). The hook
collects the tables a transaction touched; `keys_for_table` in
`crates/amux-server/src/api/live.rs` maps each table to the view keys that read
it; after the transaction commits, each key is published once. Nothing is
published for a rolled-back write. Writes that are not in the database call
`live::touch(key)` themselves (today: the held-email files in
`api/email_approval.rs`). The SSE stream (`api/sse.rs`) coalesces keys for
250 ms and sends the existing event shape, `{"type":"invalidate","keys":[...]}`.
A key carries no data, so scoped members receive it too and their refetch is
filtered at the read boundary as usual.

SQLite does not call the hook for `WITHOUT ROWID` tables or for a `DELETE` with
no `WHERE` (the truncate optimisation). None of the mapped tables is `WITHOUT
ROWID`; a write path that clears a mapped table wholesale should call
`live::touch` as well.

So a new write site on a mapped table is live with no extra code. A new view
whose data lives in a new table needs one line in `keys_for_table`.

**Client.** `_liveView(name, {keys, entities, load})` in
`crates/amux-dashboard/static/app.js` registers a view. When an invalidate key
or a matching `state` entity arrives, the view reloads if it is the one open:

- once per burst (400 ms, or the view's `minGapMs`);
- never while the tab is hidden; it reloads once when the tab is shown again
  (`_onClientResume` calls `_liveViewResume`);
- never under an edit box: focus in a text field inside the view defers the
  reload until it leaves, and Outbound's own `_obEditing` still holds its
  render;
- on the polling fallback's 5 s cadence when the stream is down
  (`_liveViewPollTick` in `enablePollingFallback`).

Loaders render in place: filters, selection and the open item live in
variables the render reads back, and `_liveViewKeepScroll` restores the list
and detail scroll positions.

Board, Workers and Messages keep their own branches in `connectSSE` (they
predate this and have their own coalescing and CDC paths).

## Data with no change signal

Owner, 2026-12-25: "Make it so shit updates automatically like for example email so
I dont have to refresh my screen or the metrics utilization stuff etc. this should be
entirely reusable across the system", with the client's bandwidth in mind.

Metrics, a folder on disk and a provider's usage have no write to hang a key on. Their
views name two more things, and the same registry does the rest:

```js
_liveView('files', { every: 8000, reads: () => ['/api/ls?path=...'], load: () => loadFiles(_filesPath) });
```

While the view is open and in front, its `reads` are asked again with the tag of what
the page holds. `load` runs only when one of them has news, and is handed the answer
that was just read, so nothing is downloaded twice. A view may have keys as well.

**The tag.** `live::layer` (api/live.rs) wraps every route and gives each JSON answer up
to 16 MB an `ETag` made from its content. The device cache (`state/readcache.mjs`)
sends it back as `If-None-Match`; when nothing changed the server answers `304` with no
body. This covers every read of the page, live or not. The handler still runs, with its
access checks: a tag saves the transfer and the redraw, never the query. A handler's
own `ETag` stands. The answer is marked `no-store`, so the browser does not keep a
second copy: the device cache is the one copy and leaves secrets out.

**The gap** (`state/pace.mjs`) starts at `every` and is widened by:

| What | How much |
|---|---|
| tab hidden, or no connection | it does not ask; it asks once when shown again |
| data saver or 2G / 3G, cellular, or small answers over 1 s | 4 times / 2 times |
| the same answer again and again | up to 4 times; a tap on the screen resets it |
| the size of the last answer that had news | 6 MB a minute per screen, 600 KB when slow, 120 KB on data saver |
| how long the answer took | 20 times that, so a 4 s report runs at most every 80 s |
| failures | doubles, up to 5 minutes |

Safari and Firefox do not report the connection, so the time of the last few "same"
answers stands in for it. A change that has a key shows at once; only a
reload that took over 2 s rests (five times its length), and a slow connection leaves 3 to 10 s
between two.

**Nothing under the reader moves.** A refresh waits while a field in the view has focus,
words are selected, or the view says it is `busy` (unsaved policy changes, ticked mail).
Loaders read `_liveQuiet` and leave out their "Loading" line.

**Records in files.** `keys_for_route` (api/live.rs) maps a route to the views a
successful write to it changes (policies, connectors, apps, habits, models). It is the
file counterpart of `keys_for_table`.

**Mail.** The mailbox watcher reads each mailbox's `historyId` every 15 s (one Gmail quota
unit). It moves when anything in the mailbox does, on any device, and publishes `email`.
Gmail's push needs a paid Pub/Sub topic; this needs nothing.

A new screen must appear in `_liveView` or, with its reason, in `_LIVE_ELSEWHERE`:
`e2e/live-views.test.mjs` fails otherwise.

### What others do

- Linear keeps the data on the device and sends only what changed since the last sync id
  ([Scaling the Linear sync engine](https://linear.app/now/scaling-the-linear-sync-engine)).
  amux has that for the board. A full sync log for every screen was not built: most of
  these screens are computed when asked for, so there is no change to log.
- SWR shows the last answer, asks again on focus, on reconnect and on an interval, and
  stops when hidden or offline ([SWR revalidation](https://swr.vercel.app/docs/revalidation)).
  The rules above follow it and add size, cost and connection.
- Conditional requests are HTTP's own answer to "has it changed"
  ([Revalidation](https://developers.cloudflare.com/cache/concepts/revalidation/)).
- Gmail's sync guide polls history from a known id
  ([Synchronize clients](https://developers.google.com/workspace/gmail/api/guides/sync)).
- `navigator.connection` is missing in widely used browsers
  ([MDN](https://developer.mozilla.org/en-US/docs/Web/API/NetworkInformation)), hence the stand-in.

### Answers that were too big to repeat

Measured 2026-12-25 on the owner's server, before compression:

| Read | Before | Now |
|---|---|---|
| Boxes, every 15 s while open | 38 MB; 37 MB was the names of files a settings copy had skipped | counts in place of the names |
| Schedules, after every run of any schedule | 9.5 MB: 4,045 rows, 3,696 of them finished | `?index=1` (each id with a tag of its row), then `?ids=` for the rows that differ |
| Schedules, on opening any worker, for one badge | 9.5 MB | `?session=` |

## Log signals

- Server: `live::stats()` counts every published key, per key, joined into
  `GET /api/debug/sse` as `live_invalidates` (`null` when the counter could not
  be read). A hook that fails to install logs `verdict=live_view_hook_uninstalled`.
- Client: the first refresh per view and key logs
  `verdict=live_view_refreshed view=<name> key=<key>`; `_liveViewStats` counts
  every refresh, and a summary beacon (`kind: live-view`) goes to
  `/api/client-debug` at most every 10 minutes, with `reads` (asked, same, bytes
  downloaded, bytes saved) and the connection it was paced for.

## Inventory

"Before" is how the view refreshed on origin/main before this change. "Now" is
after it.

| View | Shows | Before | Now | Server writes that change it |
|---|---|---|---|---|
| Workers (sessions) | the fleet | SSE `sessions` key | unchanged | worker/session state events |
| Board | cards | SSE `board` key, CDC patch | unchanged | task state events, board_change_log |
| Messages | message log, conversations | SSE `messages` key, conversation state events, 2.5 s/5 s polls while open | unchanged | Message and conversation events |
| **Outbound** | held and decided outbound on every channel | on open, then a 30 s timer | **live: `outbound`** | outbound_requests, crm_touches, social_queue, bridge_outbound, _amux_approval_cards (hook); held-email files (`live::touch`) |
| Email approvals banner (every page) | held emails | 60 s poll | **live: `outbound`**, 60 s poll kept for expiry | held-email files |
| **Social** | the post queue, slots, analytics | on open only | **live: `social`** | social_queue, social_slots, social_posts |
| **Calls** | requested and placed calls | on open only | **live: `calls`** | calls |
| **Scheduler** | schedules, runs, audit | on open; system jobs on a timer | **live: `schedules`** (3 s minimum gap) | schedules, schedule_runs, schedule_audit |
| **Calendar** | amux events, board cards, Google layers | on open; Google layer every 60 s | **live: `calendar`** for amux events; board via `board`; Google stays on 60 s | cal_events |
| CRM | contacts, companies, deals, touches | `crm_*` state events | folded into the registry: `crm` key and `crm_*` entities | every crm_* table |
| Journal | entries | an invalidate `journal` branch the server never sent | **live: `journal`** | journal_entries |
| Home | goals, reminders, answers | 2 s/4 s timer while open | unchanged | (already near-real-time) |
| Logs / Activity | request and event log | SSE `logs` + timer | unchanged | |
| **Files** | a folder | on open | **live: asked every 8 s** | the filesystem |
| Scratchpad / clipboard | clipboard history | 3 s timer | unchanged | clipboard state event exists; the timer already covers it |
| Record | recordings | recorder timers while recording | unchanged | files |
| **Dictation** | dictionary, transcription config | on open | **live: `dictation`** | its own routes |
| **MDAI** | .mdai files and runs | on open; 4 s while a node runs | **live: `mdai`**, asked every 15 s on the list page | files in the MDAI folder |
| **Apps (pages)** | published apps | on open | **live: `pages`**, asked every 60 s on the list | page-links routes |
| **Artifacts** | files workers produced | on open | **live: asked every 60 s** (30 s in a worker) | worker output folders on disk |
| Photos | the photo library | on open | unchanged, on open | the filesystem |
| **Tasks** | task history | on open | **live: asked every 60 s**, the page you are on | turn history; no key, because the query is heavy and a busy fleet would run it without end |
| Groups | worker groups | on open, re-render on sessions | unchanged | sessions SSE covers membership |
| **Analytics** | events of each site and app | on open | **live: asked every 10 s**, redrawn when a new event arrived | computed |
| **Scheduling** | event types, meetings, polls | on open | **live: `bookings`**; held on its Settings form | the `bk_` tables, written by you and by visitors |
| **Pipelines** | releases and checks | its own 10 s timer, in place | unchanged | computed |
| **Metrics, Cost, Disk** | computed rollups | on open; resource and reclaim timers | **live: asked every 10 to 60 s** by how much each costs | computed |
| **Email (inbox)** | Gmail | on open | **live: `email`** | the mailbox `historyId`, and mail sent or filed from amux |
| **Connectors** | connector status | on open | **live: `connectors`**, asked every 60 s | connector routes, server.env |
| **Policies** | standing approvals | on open | **live: `policies`**, asked every 60 s; held while you have unsaved changes | policy route |
| **Skills, Habits, Models, Boxes** | tools | on open; Boxes on a timer | **live: their own keys**, and asked every 15 to 60 s | their tables and routes |
| Hotkeys, Vault, Draw, SQL, Map, Torrents, Terminal, Browser, Graph, Craft, Photos, Factories | tools | their own timers or on open | unchanged; `_LIVE_ELSEWHERE` says why for each | local tools, not shared server records |
| Peek: Messages | one worker's messages | SSE `messages` | unchanged | |
| Peek: Steering | queued steering | `alerts` SSE | unchanged | |
| **Peek: Artifacts, Schedules** | one worker's slice | on open | **live**: asked every 30 s; `schedules` | |
| Peek: Tasks | one worker's tasks | on open | unchanged | |

A view that "stays" keeps itself current another way, or its reload would disturb what
the owner is doing; the row says which.
