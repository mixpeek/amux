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

## Log signals

- Server: `live::stats()` counts every published key, per key, joined into
  `GET /api/debug/sse` as `live_invalidates` (`null` when the counter could not
  be read). A hook that fails to install logs `verdict=live_view_hook_uninstalled`.
- Client: the first refresh per view and key logs
  `verdict=live_view_refreshed view=<name> key=<key>`; `_liveViewStats` counts
  every refresh, and a summary beacon (`kind: live-view`) goes to
  `/api/client-debug` at most every 10 minutes.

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
| Files | a folder | on open | unchanged, on open | the filesystem: no change signal |
| Scratchpad / clipboard | clipboard history | 3 s timer | unchanged | clipboard state event exists; the timer already covers it |
| Record | recordings | recorder timers while recording | unchanged | files |
| Dictation | dictionary, transcription config | on open | unchanged, on open | low churn, edited from this view |
| MDAI | .mdai files and runs | on open; 4 s while a node runs | unchanged | files in the MDAI folder; a reload resets the page to the list, so it is not driven by keys |
| Apps (pages) | published apps | on open | unchanged, on open | app directories |
| Artifacts | files workers produced | on open | unchanged, on open | worker output folders on disk |
| Photos | the photo library | on open | unchanged, on open | the filesystem |
| Tasks | task history | on open | unchanged, on open | turn history; candidate for a key (`_amux_turns`) once it has a reload that keeps paging |
| Groups | worker groups | on open, re-render on sessions | unchanged | sessions SSE covers membership |
| Metrics, Cost, Disk | computed rollups | on open; resource and reclaim timers | unchanged | computed, no write to hang a key on |
| Email (inbox) | Gmail | on open | unchanged | external (Gmail) |
| Connectors | connector status | on open | unchanged | server.env and external probes |
| Policies | standing approvals | on open | unchanged, on open | low churn; candidate for a key |
| Skills, Hotkeys, Vault, Draw, SQL, Map, Torrents, Terminal, Browser, Graph | tools | their own timers or on open | unchanged | local tools, not shared server records |
| Peek: Messages | one worker's messages | SSE `messages` | unchanged | |
| Peek: Steering | queued steering | `alerts` SSE | unchanged | |
| Peek: Tasks, Artifacts, Schedules | one worker's slice | on open | unchanged | Schedules tab reuses `renderScheduler`; candidate for the `schedules` key |

A view that "stays" has either no server-side change signal (the filesystem,
Gmail, Google Calendar) or a reload that would disturb what the owner is doing;
the row says which.
