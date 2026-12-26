# What an artifact is, and how one is shown anywhere

Audit of `origin/main` at `fb5bc1530`, 2026-12-25. The owner asked for a definition of the things
people create in amux, a repeatable way to embed them as Craft grows, and whether it is worth doing.

**Built 2026-12-25** (the owner: "artifacts can be used anywhere and pull from anything"). One table
of kinds, one way to name anything, one viewer for the dashboard and for apps. The editors stay in
amux: an app shows a thing and links to where it is edited.

## Definition

An artifact is something a person made or asked for that they would open, send or show on its own.
Three tests, all required:

1. It has an address: a file path, or an app and an id.
2. It can be shown without the chat, card or worker that produced it.
3. Someone would want it again after the work is over.

| Backed by | Examples | Address |
|---|---|---|
| A file, finished | PDF, deck, document, sheet, image, video, sound, web page | `file:<path>` |
| A file, editable | `.filmcraft`, `.vectorcraft`, `.figcraft`, `.excalidraw`, `.psd` | `file:<path>` |
| A record in a built-in app | a signature document, a booking page, a saved chart or dashboard | `<app>:<id>` |

A published app is where artifacts are shown. It is listed under Apps and is not an artifact here.
Source code, logs, messages, and commits or PRs are not artifacts either.

**The name is already taken twice.** `/api/artifacts` lists documents. `_amux_task_artifacts` holds
proof that a card is done (31,281 rows, 24,770 of them `implementation`). They should stay separate,
and screens should call the second one evidence.

**This adds no ninth primitive** (VISION.md A1). A file stays a file and a record stays in its app's
tables. The address is a way to name either one. There is no new artifacts table.

## What the audit found (before this was built)

- **The Artifacts tab cannot see Craft's own work.** `artifact_kind` (api/artifacts.rs) recognizes 0
  of the 27 native Craft formats. On this Mac, 555 of the 1,067 files in `~/Craft` match its list.
  The 512 it misses include 193 `.filmcraft`, 143 `.wav` and 68 `.effectcraft` files.
- **Six places decide what kind of file something is:** `artifact_kind`, `ext_openers`
  (file_openers.rs), and `_RICH_KINDS`, `_craftArtKind`, `_TOOL_VIEW_EXTS` and `_fileTypeIcon`
  (app.js). They disagree: `.wav` is Audio in chat and nothing in Artifacts.
- **Five places draw a small preview:** `_artThumbHtml` (Artifacts and Craft), `_cvThumbsHtml`
  (chat, images only), `_outcomeThumb`, `_sqPoster` and `_drawLibThumb`.
- **Built-in apps have no common shape.** Signatures mounts with `(body, bar, opts)`; Scheduling and
  Analytics with `(root, path, go)`. None can show one record by itself.
- **The editor is tied to one screen.** `_toolMount` keeps a single session (`_toolSess`), and
  opening a second file closes the first.
- **Embedding rules already differ by app, correctly.** A booking page may be framed by any site.
  A signing page may be framed by none, so nobody can trick a signer into a click.
- **No app has asked for this yet.** This Mac has 2 worker-backed apps; neither calls `amux.file` or
  contains an iframe. Their `file` call reads only their own folder. The 7 internal apps that run on
  a port were not inspected.

## How it works

**The kinds** are one table at the top of `static/artifact.js`: the label, the icon, the file formats
and how the kind is drawn. The server reads the same text (`api/artifact_address.rs`), so it and
every screen agree. A test fails when a Craft app opens a format with no kind. To add a format, add
it to one list.

**The address** is `file:/full/path`, `signatures:<id>`, `scheduling:<id>` (an event type or a poll)
or `analytics:<id>` (a saved chart or dashboard). `GET /api/artifacts` lists what there is with each
address, and `GET /api/artifacts/resolve?address=` describes one in the same shape for every source.

**The viewer** is `AmuxArtifact.mount(element, address, { mode: 'card' | 'view' })`. It returns
`{ ready, destroy }`. It does not know where it runs: the dashboard and an app each tell it how to
ask for things (`configure`).

| Where | What it uses |
|---|---|
| Artifacts tab | The kinds, the small preview, and the viewer for a record. Projects and From apps have their own chips; All leaves projects out until you search. The top-level tab also lists files in the Craft folders. |
| Craft | The kinds and the small preview |
| Chat | The kinds, for the name and icon on a file. Pictures in a message keep their own row. |
| An app (`amux.artifact(element, address)`) | The viewer, for what its `artifacts.json` names |

**What an app may show.** Its worker lists the addresses in `artifacts.json` in the app's folder.
Anything else is refused, and so are keys, credentials and files amux's own guard refuses. The page
gets the bytes and never a token. Whoever can open the app sees what it shows. A file over 40 MB is
not sent. An app on a public link has no `amux` object, so it can show none of this; share the file
itself for that, which needs the owner's approval as before.

**To add a built-in app's records:** write `artifacts` (the list) and `artifact` (one), as
`api/bookings/mod.rs` does, name the app in `artifact_address.rs`, and add its kind to the table.

## Not doing

- **Editors inside other apps.** They are 10 to 200 MB each, their bridge accepts only amux's own
  origin, and published apps run in a separate one. Loosening that would let an app write files as
  the owner. A view with an Edit link covers the need.
- **A new database table, or copies of files.** Both would go stale.
- **Finding which project a video was exported from.** Useful later. Only saves made in the browser
  editor could record it today; workers' exports could not.

## Risks

- A path stops working when the file is renamed. The viewer must say the file moved. If this proves
  common, add stable ids then.
- The list of every worker's walks the Craft folders after the workers' own, on the same time budget,
  so on a slow disk they can be missing until the next request. The reply says so (`complete: false`).
  out of the first view.
