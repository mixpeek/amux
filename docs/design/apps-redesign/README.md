# Apps tab redesign: mockups (2026-12-14)

Owner, 2026-12-14: redesign the Apps tab; it is missing functionality and is not intuitive.
Keep the brand. Make it robust, give a clear way to annotate an app and send the notes to its
worker, use progressive disclosure, give each app a unique short name, and make the
publishing prefixes consistent: `/f/` files, `/i/` apps inside amux, `/a/` public apps.

Mockups first, for the owner's review. Built since (2026-12-15):

- Stage 1: short `/i/` `/a/` `/f/` addresses, one status word per card, items waiting
  on you first (`api/deep_links.rs`, `public_links.rs short_path`).
- Stage 2: annotate an open app and send the notes to the worker that built it
  (`app.js _ann*`, `e2e/apps-annotate.spec.ts`).
- Stage 3: those notes are shared live in the `doc:apps.<id>` Yjs room, with who is
  here and named cursors (same spec, the two-window test).
- Still to build: versions, data and logs behind the folded tabs; Draw and the
  typing indicator on the same layer.

| Image | What it shows |
|---|---|
| `1-apps-list.png` | The list on a desktop: one main action, approvals at the top, cards with preview, status, building worker, audience and address; everything else in the ⋯ menu |
| `2-annotate.png` | An app open in annotate mode: pin or mark an area, notes carry the element, a screenshot, the address and the version, one send to the worker that built it, then delivered, worked on and fixed in a version |
| `4-live-together.png` | Real-time collaboration: who is here (people and workers), live labelled cursors, one shared set of notes with replies, the worker marking the note it is on, and the preview updating when it saves |
| `3-phone.png` | The same on a phone (one row of controls, notes in a sheet) and the Name and address sheet with the slug and the `/i/` `/a/` `/f/` prefixes |

How the live layer works, and why it extends amux's realtime rooms rather than adding a Yjs
server: `realtime.md`.

Each image is rendered from the HTML file beside it (brand tokens from
`docs/design/brand-proposal/`, IBM Plex from `crates/amux-dashboard/static/vendor/fonts/`, Lucide
icons in `icons.js`).

What changes from today's tab:

- **Previews that show something.** Today most cards are a blank box saying "No preview".
- **One status vocabulary:** waiting on you, running, stopped (with Start), public.
- **The worker that built an app** is on its card and is who notes go to.
- **Annotate and send** replaces describing a change in words somewhere else.
- **Readable addresses:** `/i/prospecting` replaces `/app/884fe26e9d0d47ded0471b…`. The old
  address keeps working and forwards.
- **Progressive disclosure:** the card shows four facts. Versions, data, sharing, logs and
  Remove sit behind ⋯ or a folded tab. Remove asks first and is no longer a red button on
  every card.
