# Offline-first, cross-platform: where amux stands (2026-12-06)

Owner request MSG-128987 (2026-12-06): production-grade offline-first across
iOS, macOS and mobile web; maximum usable screen; native-feeling navigation,
push and fast cold starts; every workflow tested across devices, network
interruptions, restarts and concurrent edits.

This file maps each part of that request to the mechanism that already does it,
the test that proves it, and what is still open. Read it before adding another
offline or layout mechanism: most of the request already exists, and a second
copy of a mechanism drifts from the first.

## Offline and sync: built, tested

Baseline run on origin/main e418392db, 2026-12-06, the three e2e targets
(desktop Chromium 1280x800, mobile Chromium 375x667, iOS Safari WebKit on an
iPhone 15 profile): **102 passed, 3 skipped, 0 failed** across
`lifecycle/offline-roundtrip`, `lifecycle/blocked-outbox`, `mobile-offline-ux`,
`outbox-server-reconnect`, `outbox-connectivity`, `files-offline-cache`,
`sw-offline-notice`, `sse-force-reconnect-from-polling` and four mobile layout
specs.

| Request | Mechanism (crates/amux-dashboard/static) | Proof |
|---|---|---|
| Persistent local cache | IndexedDB `amux` v5: `kv`, `issues`, `statuses`, `files`, `uploads`, `uploadChunks`; the service worker's shell cache (`sw.js`) | `files-offline-cache`, `offline-prefetch-*` |
| Optimistic updates | A queueable mutation returns a marked 202 (`X-Amux-Outbox: queued`) and the view applies it at once (`_outboxQueueable`, `_outboxAccepted`); board edits apply locally and roll back on refusal (`updateBoardItem`) | `lifecycle/offline-roundtrip` |
| Durable offline mutation queue | The outbox: every POST/PATCH/PUT/DELETE with a string body, minus `_OUTBOX_SKIP` (actions that must be answered now); Web Locks for storage and delivery; a settled ledger that restores an entry lost from the queue (`outbox_entry_restored`) | `outbox-*` specs, `lifecycle/blocked-outbox`, `outbox-idb-reset` |
| Automatic sync | Delivery on `online`, `visibilitychange`, `pageshow`, `focus` and SSE reconnect (`_onClientResume`); a sync banner with per-operation state, beaconed as `sync_banner_shown` / `sync_banner_cleared` | `outbox-server-reconnect`, `mobile-offline-ux` |
| Conflict resolution | Files: a refused save merges three ways and shows Keep mine / Take theirs on the same lines (`_merge3`, `file_conflict`). Board: edits to one card are chained so each carries the previous reply's `rev`; a refused edit rolls back with the server's reason. Messages: an unanswered send asks before resending (`_outboxNeedsDecision`) | `md-collab`, `messages-collab`, `dashboard-race-guards` |
| Reconnection without loss | Server ping every 10s, client declares the stream stale at 18s and reconnects; polling fallback fetches sessions and board | `sse-force-reconnect-from-polling`, `e2e/chaos/offline-fleet.mjs` |
| Safe areas, dynamic viewport, keyboard | 121 `env(safe-area-inset-*)` uses and 77 `dvh`/`svh` in `app.css`; `visualViewport` handling for the keyboard in 24 places in `app.js` | `peek-desktop-no-keyboard-pad`, `ios-safari` target |
| Push | Web push in `sw.js` (`push` event); device notifications only while amux is not in front (`amux_notif_bg_only`) | `sw-offline-notice` |

Cold start, measured 2026-12-06 against the live server from this Mac (iPhone 13
emulation, Chromium): first worker card at **1.56s** on a first visit and
**0.36s** on a return visit. Not measured here: the offline cold start on the
live origin, because headless Chromium will not register a service worker over
its self-signed certificate. The e2e suite covers that path over plain HTTP.

## Screen real estate: the gaps were here

Measured on the live dashboard, iPhone 13 (390x664 visible) and 1440x900:

| Finding | Before | Fix |
|---|---|---|
| Held-email banner opened in full on every view | 45% of the phone screen, 44% of the desktop | Folded to one line by default; a tap opens it and the device remembers (7ae89f719) |
| Board: a second "Board" title under the tab that says Board; collapsed Backlog and To Do stubs filled the first screen | First open column: a 21px sliver | Title hidden on a phone, its + in the control row; the row opens on the first open column (`board_phone_open_first`) |
| Scheduler: four control rows | List top 373px | Two rows; list top 267px |

Still open, in order of screen cost on a phone:

1. **Global chrome is two rows (header 60px + tabs 45px).** The header row holds
   back, the org initial, the live dot, the bell, the needs-input count, + and
   the gear. Merging it with the tab row is the largest remaining saving and the
   largest change; it needs the owner's eye on the design before it is built.
2. **The folded banner still wraps to two lines on a phone** (about 50px): the
   headline and "Open in Outbound" are both long. A short phone label
   ("6 held", "Outbound") would make it one 44px line.
3. **Workers: search and group chips are two rows.** The chips could join the
   search row and scroll sideways.

## How to check a layout change

`e2e/mobile-page-tops.spec.ts` is the pattern: at 390px, assert what is hidden,
that each moved control is on screen and on its row, that nothing scrolls the
page sideways, and that the desktop still shows what the phone hides. Run it with
`AMUX_DASHBOARD_DIR=<your static dir>`, since the harness otherwise serves the
committed HEAD, and confirm the new cell fails without your change.
