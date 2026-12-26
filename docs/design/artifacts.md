# Artifacts

What counts as an artifact, and the way one is shown anywhere: `docs/design/artifact-embeds.md`.

## The problem

Doron, 2026-11-28:

> Across my workers I create documents: a PDF, a pitch deck, an HTML file, a one-pager. I
> can't find them in the file browser; it's too complex. Like Apps, I want an Artifacts tab:
> one in each worker's detail view, and one top-level tab for all artifacts across workers.
> If I made a deck I can visually see the deck; a PDF one-pager, I see it. Then I go straight
> to what I created, in that worker or across all of them.

The Files tab's "Only this worker" toggle (`worker_files.rs`) gets part of the way, but it
reads only Edit/Write calls. Most documents are rendered by a script a worker runs through
Bash (Playwright to PDF, python-pptx, pandoc), so the files Doron means are mostly the ones
that list misses.

## What the MVP does

- **Server.** `GET /api/artifacts` (every worker) and `GET /api/sessions/{name}/artifacts`
  (one worker), in `crates/amux-server/src/api/artifacts.rs`. An artifact is a file with a
  format in the kinds table (`static/artifact.js`), or a record of a built-in app. Markdown and csv
  are left out as too noisy.
  Two sources, merged by path:
  - `written`: the worker's own Edit/Write calls, from the files-written index (reused, not
    re-parsed). A written file belongs to every worker that wrote it.
  - `folder`: a walk of the worker's folder (`CC_DIR`) for artifact files modified in the last
    `days` (default 90, `?days=`). A folder-found file belongs to the worker whose folder is
    the deepest one holding it, so a worker at `/home/amux` does not claim
    `/home/amux/customers/x/...` when worker `x` lives there. The walk skips dot-directories,
    `node_modules target venv __pycache__ dist-ssr site-packages`, nested git repositories
    (another checkout is code, not this worker's documents) and symlinks, and stops at depth 6
    and 200,000 entries. A walk cut short replies `complete: false` with `incomplete_because`,
    and the page asks again.
  - Each row: path, name, ext, kind (deck/pdf/page/doc/sheet/image/video), size, modified,
    workers, source, sources, exists. Newest first, existing files only, at most 2,000. Past
    that, each worker, Craft and the built-in apps get an even share of the 2,000.
- **Every worker's list is kept.** The last one is answered at once, from
  `~/.amux/artifacts-list.json` after a restart, and a full scan runs behind it, one at a time.
  `refreshing` says one is running and `scanned_at` when the list was made. A scan rests five times
  as long as it took. Only a server with no kept list makes the page wait. A registry replaces the
  scan (`artifact-embeds.md`, "How this fits the platform plan").
- **Access.** The per-worker route sits under `/api/sessions/{name}/`, so a scoped member gets
  it exactly when they can see that worker. `/api/artifacts` is not admitted for scoped
  members (the member guard refuses unlisted paths), so it is the owner's and global members'
  only; the page tells a scoped member to use a worker's tab.
- **Dashboard.** A top-level Artifacts tab right after Apps, and an Artifacts tab in the worker
  detail view right after Files (a saved tab order gets it there too, not at the far end).
  Both render one grid of cards: an image shows itself, a PDF its first page (pdf.js, which the
  viewer already loads, on screen only, two at a time, else an icon), an HTML page a scaled
  `sandbox=""` frame with no pointer events (no script runs, opaque origin), and a deck, doc or
  sheet a type card. Each card names the file, the worker and "edited 2h ago". Type chips
  (All, Decks, PDFs, Pages, Docs, Images, Video), a search box, and on the top-level tab a
  worker filter. A click opens the file in the existing viewer (`openFilePreview`). One row of
  controls on a phone, scrolling sideways; two cards per row at 375 px.

## Deliberately out

- Pinning or hiding an artifact, renaming, or grouping by project.
- Sharing an artifact from its card through `amux publish` / Apps' public files.
- Server-side thumbnails (rendered and cached once). Today every card is drawn in the browser.
  A pptx or docx has no visual preview, only a type card.
- Codex and Gemini transcripts: `written` reads Claude transcripts only, as files-written does.
  Their workers still get folder artifacts.
- Artifacts outside every worker's folder that no worker wrote with Edit/Write (a script that
  writes to `/tmp` or `~/Downloads`).
- Live updates over SSE. The tab refreshes when opened.

## Open questions for the owner

1. **Folder attribution is by place, not by author.** A file in a worker's folder counts as
   that worker's artifact even if a peer or the owner put it there. That is what makes Bash
   renders show up at all; is that trade right, or should folder-only rows be labelled
   ("in its folder") differently from written ones? The reply already carries `source`.
2. **Workers sharing a folder.** Five workers on this box run in `/home/amux`; a file there
   shows under all five. Would a recorded Bash write (a PostToolUse hook noting new files after
   a Bash call) be worth adding to the files-written index so attribution becomes exact?
3. **Scoped members and the top-level tab.** Should `/api/artifacts` be admitted for scoped
   members and filtered to their workers' folders (as `/api/sessions` is), rather than refused?
4. **Nested repositories are skipped.** A worker whose documents live inside a nested git
   checkout below its folder will not see them unless that checkout is its own folder or it
   wrote them with Edit/Write. Keep, or make it a setting?
5. **Budget.** Settled 2026-12-26: it did show up, so every worker's list is kept and scanned behind
   the page (above).
