<!-- rules: parent=../../CLAUDE.md owner=amux-vision enforces=A4,A7,A8 -->
# amux-dashboard

The single-page dashboard the server serves: `static/` (`index.html`, `app.js`, `app.css`,
`sw.js`, `state/`). The Mac app and the phone app show this same page.

## After an edit

- `node --check crates/amux-dashboard/static/app.js` (the PostToolUse hook runs it on saves).
- Before push: `scripts/spa-lint.sh`, `node scripts/button-audit.mjs --check`, and
  `node --test tests/dashboard-outage-recovery.mjs e2e/*.test.mjs`. `node scripts/build-state.mjs`
  regenerates `state/control-registry.json` and `docs/ux/button-feedback-audit.md`.
- The client version is derived: `app.js` and `sw.js` hold `__AMUX_ASSET_VER__`, and the
  server stamps a content hash of `static/` when serving. Do not bump it.

## Reuse the paradigm that exists (A8)

Before building a view, find the one amux already has for that job and render through it: a
folder is the file view (`_feCrumbsHtml`, `_feBuildRow`, `_feParentRow`, `_feEmptyRow`,
`_feStatusText`), a prompt is `showConfirm` / `showPrompt`, a dialog is
`.modal-overlay > .modal`. If it lacks a hook you need (a root, an open callback, a filter),
add the hook to the shared one. Specimen, 2026-10-16: the MDAI tab (since removed) grew its own folder table,
breadcrumb and "Folder" line beside the Files tab, and the owner asked for it to be "the same file
directory / file view as any other file view". Catalogue: `docs/ui-style-guide.md`.

It is a standing rule for every component, not only views (owner, 2026-12-24: "Add a standing
rule to re-use existing components wherever possible"). A folder or file picker is the file view
in a modal, a row's actions are the shared ⋯ menu (`_showFilesMenu` and its items), a viewer is
the file viewer. Search for the existing one before writing markup, and say in the commit which
shared piece the change renders through, or why none fits. Two more specimens from that day:
Home's "Folder for new chats" dialog had its own folder browser beside the file view, and a
worker's Files tab left the worker view instead of opening inside it.

## A new layer gets Back, an address and a crumb (A8)

A view below a tab (a folder, a section, an open record, a conversation) registers one entry in
`_navSubs` in `app.js`: `get()`, `set(sub)` and `crumbs(sub)`. That gives it a history entry, an
address (`&at=`) that a reload opens, a crumb in the shared trail (`_navTrail`) and the header ‹,
and wraps its open function in the list beside `_navSoon`. A dialog needs nothing: Back closes any
full-backdrop dialog on `<body>` (`_topModal`). Never add a second back button, a hand-rolled
`pushState` or a breadcrumb of your own. Model and audit: `docs/ux/navigation-audit.md`; proof:
`e2e/navigation-back.spec.ts`.

## Every UX change: test it on desktop and on a phone

The owner, 2026-11-19: "whenever you introduce something that changes amux ux you test it on
desktop and mobile to ensure it doesnt disrupt real estate." A UX change is anything a person
sees or touches: a control, a view, a list, a banner, a row of cards, CSS, or JS that adds or
moves markup. Before calling it done:

- Run its e2e spec on `desktop`, `mobile` and `ios-safari`, the three projects in
  `e2e/playwright.config.ts`. A phone-only or desktop-only behaviour still runs on all three
  and asserts the other side is unchanged.
- Screenshot it at 1280 px and at 375 px, in the real dashboard (the live server, or
  `AMUX_DASHBOARD_DIR` pointed at your static files), and look at both. On the phone, count the
  rows above and below the content, and check the content keeps at least half the screen
  (`e2e/messages-mobile-one-row.spec.ts` measures both). On desktop, check nothing pushes the
  main view down or sideways.
- If the change takes space, the spec asserts it: a box height, a row count, or that it is not
  rendered on a phone. Specimen: the "Conversations from Intent" cards took the top third of a
  worker's Messages tab on a phone; they moved to their own Intent tab, shown only for a worker
  that has some, and `e2e/peek-intent-tab.spec.ts` pins it on the tab row.
- Say in the commit message which widths you checked and what you saw.

## CSS and the phone

- New UI fits the existing `@media (max-width: 600px)` breakpoints. Touch targets are at least
  44x44 on mobile. `env(safe-area-inset-*)` for anything at a screen edge (iOS PWA notch); the
  viewport uses `viewport-fit=cover`, so fixed overlays extend to the physical edges. Flex
  containers must not overflow a 375px screen.
- **One row of controls above the content and one below, on a phone** (owner, 2026-10-21). A
  new control joins that row: it scrolls sideways (`flex-wrap:nowrap; overflow-x:auto`) or goes
  behind a `⋯` menu. Never a second row, never a new bar. `e2e/messages-mobile-one-row.spec.ts`
  is the pattern for pinning it. Screenshot at 375px and count the rows before calling a UI
  change done.
- Use the component contract in `docs/ui-style-guide.md` and Settings → Style guide: `.btn`,
  `.input`, the shared dialog helpers, and theme and spacing tokens (no raw px, `var(--font-ui)`
  with no fallback). Fix a recurring pattern in the shared class. Keep the owner's toolbar
  icons. Primary fills pair `--accent` with `--on-accent`; check focus, disabled, loading and
  invalid states in both themes.

## Controls that render per worker

For worker cards, the send composer, peek overlays, or any control drawn per session:

- Test every state combination: a control driven by two booleans has four states. The
  send-split button is `{send,queue} x {active,idle}` and the bug was in one quadrant.
- Test across workers with different statuses (active, idle, waiting, paused, stopped,
  unattributed); clicking one card's control must not change another's.
- Test after a re-render (`_fetchAndRender()` or an SSE update). A fix that survives the first
  render and breaks on refresh is worse than none.
- Text and class must agree: a button that says "Send" and carries `mode-queue` is this bug.
- The peek overlay and the cards draw from different roots (`#peek-overlay` vs `.card`); test
  each.
- A global mode must look global: every card shows the same label after the toggle. Keep
  per-session delivery detail in tooltips.
- An SSE re-render can overwrite `_syncComposerPending`; after editing the composer, check a
  live dashboard with workers changing status.

## Work that goes on after the press (A4, A8)

Start it with `runOp()` and put `data-op="<kind>:<key>"` where it should show. The server runs and
retries it (`api/ops.rs`); Notifications, the bell and that element show it on every device. Never a
poller of your own. A long write must not go through the outbox, which gives up at 15 s and sends it
again. How: `docs/design/background-operations.md`.

## With no connection (A4)

Every read is kept as it is used and every change waits in the outbox, for all screens: write a plain
`fetch` and it works offline. `docs/design/offline.md` has the rules. When you add a write, decide
whether it may be sent hours later; a secret, a keystroke, a payment or a step that needs its answer goes
in `_OUTBOX_NOW`. When you add a list a person adds to, give it a row in `LISTS` (`state/overlay.mjs`), so a
new item shows before amux has it. A feature with its own queue passes `_skipOutbox`: the outbox answers
"ok" for something the server has not seen.

## Realtime (SSE)

`_sse_events`, `connectSSE` and `_onClientResume` carry live updates:

- The server sends a `{type:"ping"}` data event every 10s; the client declares the stream stale
  after 18s of silence and reconnects.
- `visibilitychange`, `pageshow`, `focus` and `online` all trigger `_onClientResume`, which
  refetches if data is older than 4s.
- The polling fallback fetches BOTH sessions and board. A new data source on SSE needs the
  fallback too.
- Test with two clients (desktop and phone); both should update within about 2s.
