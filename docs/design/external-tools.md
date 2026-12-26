# Outside apps in amux (external tools)

Owner, 2026-12-14 (MSG 08:16): "pull and integrate them all. I want them integrated into our file
system, worker integration / collaboration, and I want them staying up to date as the repos change
so a way to pull/update automatically (this could be amux wide reusable composable too)."

The first set is storytold's Craft apps: 16 open-source (Apache-2.0) Rust apps for design, documents,
images, audio and video (FigCraft, VectorCraft, DesignCraft, DeckCraft, WordCraft, GridCraft,
PdfCraft, PhotoCraft, LightCraft, FilmCraft, EffectCraft, CADCraft, SoundCraft, LoopCraft,
MaterialCraft, TextureCraft). Each has the same three faces, which is what makes them fit:

- a headless CLI with an MCP server (`<app>-cli mcp --headless`), confined to folders it is given;
- a browser build that a page hosts in an iframe and passes files to (`craft-web-host`: `<app>:open`,
  `<app>:save`, `<app>:saved`, `<app>:dirty`, `<app>:handoff`), the same contract for every app;
- release builds named by tag, at a commit.

Nothing here is a new primitive. The apps' files are files, the update loop is a schedule, the
workers reach them through the MCP registry they already get, and the registry is one file.

## The pieces

| Piece | Where | What it does |
|---|---|---|
| Registry | `tools/registry.json` | Every outside app: repo, what to track, its CLI, its web build, its MCP arguments, the extensions it owns. Add an app = add an entry. |
| Builder | `.github/workflows/tools-build.yml` | Every 6 h (and on dispatch): for each app, the commit it is pinned to in the registry; builds what is not built yet: the CLI for each machine amux runs on (`CLI_TARGETS`: macOS aarch64 on `macos-15`; Linux x86_64 on `ubuntu-22.04` and Linux aarch64 on `ubuntu-22.04-arm`, with the system packages the apps' own CI installs; glibc 2.35, so Ubuntu 22.04 and later and Debian 12), the browser build. Artifacts are named `tool-<id>-<sha12>-{cli-<target>,web}`. Runs on GitHub's runners, not the Mac, which runs the fleet. The build jobs have a read-only token and no secrets, since upstream build scripts run there. A separate `publish` job, which runs no upstream code and alone has `contents: write`, copies each build to the public prerelease `tools-builds` as `<name>.zip` and `<name>.zip.sha256` and removes copies of commits no longer current. |
| Installer | `scripts/tools/sync.py` (schedule, every 6 h; installs only the apps chosen in Craft > Apps; `--only` or `AMUX_TOOLS_APPS` overrides) | For each app: the same pinned commit; fetch that commit's builds by name, the CLI for this machine's target (`host_target`; a machine with none built logs `tool_cli_unsupported` and gets the browser build only) (download capped at 4 MB/s). With a GitHub token it takes the Actions artifact; with none (a customer box, `tools_sync_tokenless`), or when the artifact has expired, it takes the `tools-builds` release copy and refuses one whose sha256 does not match. On Linux, `ldd` must find every library the CLI links, else `tool_cli_missing_libs` names them and `scripts/tools/linux-runtime-deps.sh` (run by `cloud/desktop/bootstrap.sh`, `update.sh` and the Docker image) installs them. Check them (the CLI answers an MCP `tools/list`, the web build has `index.html` and its wasm); switch `current` by rename; keep the previous build. Writes `~/.amux/tools/state.json`. |
| Worker access | `scripts/tools/mcp_proxy.py`, registered once in `~/.amux/mcp.json` as `craft` | One small process per worker with three tools (`craft_apps`, `craft_tools`, `craft_call`). It starts an app's headless MCP server on first call, confined to the worker's folder and its scratch folder, and stops it after 30 idle minutes. |
| Files view | server `/tools/<id>/` + dashboard | A file with an app's extension opens in that app's browser build inside amux, fed through `craft-web-host`; a save goes back through `PUT /api/file` with the ETag it opened, so a worker's newer save is never overwritten. |

Shared code: `scripts/tools/amux_tools.py` (registry, upstream resolution, artifact names) is
imported by both the builder's plan and the installer, so they cannot disagree about a name.

Which app to use for what, for people and workers: `docs/craft-apps.md`, written from the registry's
`use_for`, `instead`, `saves` and `limits` by `amux_tools.py guide`. The Apps view and
`craft_apps` show the same fields, so there is one place to correct.

## How a file reaches an app

Two bridges, named by the registry's `bridge`:

- `craft-web-host` (the default): the app's own. FigCraft, VectorCraft, DeckCraft, WordCraft, GridCraft,
  PdfCraft, FilmCraft, LightCraft and CADCraft have it.
- `amux-page`: **the page bridge**, `static/craft-bridge.js`, for an app whose browser build takes no
  files from a page. AniCraft, DesignCraft, EffectCraft, MaterialCraft, PhotoCraft, SoundCraft and
  TextureCraft (checked 2026-12-24). The server puts it first in the app's page. It drops the file on
  the canvas as a person would, sends what the app offers as a download to amux as a save, and reports
  unsaved work from the app's own "leave site?" answer. Nothing upstream is patched, so an update needs
  no rebase. An app that starts listening for messages has grown its own bridge, and this one stands
  aside.

Two registry switches cover what differs: `start_dialog` (MaterialCraft opens behind its Home dialog,
which takes no drop; the script presses Escape first) and `own_save_name` (TextureCraft names a save after
the project, so the script puts the open file's name back). `e2e/craft-page-bridge.spec.ts` runs the
whole loop against a stand-in that only knows drops and downloads.

LoopCraft cannot be bridged: its browser build has no open or save at all. Workers use its CLI.

## How an app's program is served

An app is 10 to 200 MB of WebAssembly. `serve_file` (api/tools.rs):

- sends it as it is to a browser on this machine (`localhost`, a loopback address). Until 2026-12-24 the
  router gzipped it again for every open. Cold opens of eight apps, old and new alternating, two runs
  each on a Mac at load 110 to 130: 47 s summed before, 32 s after, faster on average for all eight
  (VectorCraft 14.4 to 9.0 s, PdfCraft 9.5 to 3.9 s);
- sends any other browser the `.br` copy the builder leaves beside it, else lets the router gzip;
- keeps a file forever only when its name carries its hash. `anicraft_bg.wasm`, `filmcraft_web_bg.wasm`
  and `parts.txt` keep their names across updates, so they are asked about each time (an ETag of the
  build's commit, answered 304). Kept forever, an update could pair new code with an old program.

## The Craft tab

Owner, 2026-12-18: "it shouldn't think about the different craft apps, just the type of asset ur
making each one should have a icon/description". The tab never names an app. `_CRAFT_KINDS` (app.js)
maps each app id to a kind of asset: its name, one-line description, icon and color. An app with no
row there still gets a tile from its registry entry.

- Home: "What are you making?", one tile per kind, then the newest files across every kind's folder.
- A kind: its folder (`~/Craft/<id>`), with New, Upload, a filter, card size and grid or list. Cards
  reuse the Artifacts previews; the list and the options menu are the Files view's own.
- New opens the editor empty. The first save makes the file in that folder under the name typed in
  the bar; a taken name gets a number, so a new file, a Save As or an export never replaces one.
  Any app may export a picture, film, sound, model or document (`EXPORTS`, api/tools.rs) as a new
  file; before 2026-12-24 a PNG export was refused unless PhotoCraft was installed.
- (Before the page bridge, 2026-12-24.) A build that runs but never posts `<app>:ready` within 15 s cannot take files (its release has no
  `craft-web-host`). The tab says so, records `tool_host_silent`, and remembers it for that build
  only, so a newer release is tried again. On 2026-12-18 that was DesignCraft, EffectCraft,
  LoopCraft, MaterialCraft, SoundCraft and TextureCraft.

## Which app opens a file

Owner, 2026-12-22: "go thru all file extensions and see which craft makes the most sense for and use
it". `_TOOL_VIEW_EXTS` (app.js) lists the formats that open in their app when it is installed; the
registry's `native` and `also` say which app. With no app, or one that does not answer, the built-in
viewer shows the file.

| Formats | App | Without it |
|---|---|---|
| xlsx, xls, xlsm, xlsb, ods, csv, tsv | GridCraft | amux's spreadsheet and CSV views |
| docx, docm, dotx, doc, odt, rtf | WordCraft | amux's Word view, or download |
| pptx, pptm, ppsx, potx, ppt, pps, pot | DeckCraft | amux's slides view, or download |
| pdf | PdfCraft; on a phone the built-in reader first | amux's PDF reader |
| psd, psb | PhotoCraft | download |
| ai | VectorCraft | download |
| fig, sketch, xd | FigCraft | download |
| idml, indd | DesignCraft | download |
| dxf, dwg | CADCraft | text or download |
| dng | LightCraft | download |
| fla | AniCraft | download |
| lottie | EffectCraft | download |

Word, Excel, CSV and PowerPoint files open in amux's preview first, with "Open in <app>" in the menu
(`_PREVIEW_FIRST_EXTS`; owner, 2026-12-24). Everything else in the table opens in its app, as amux has
nothing of its own to show it with; a PDF does too, for its comments and signing. On a phone the preview
always comes first. An app's own format (`native`) always opens in that app on a computer. The registry lists the format the app's own
save writes, pinned by `test_each_app_owns_the_format_its_own_save_writes`: five were wrong until
2026-12-24 (`.pcraft`, `.scraft`, `.loopproj`, `.mcraft`, `.ecprojx` opened in no app). AniCraft also reads
`.lottie`, which stays with EffectCraft.

Pictures, SVG, video and sound open in amux's viewers, which show or play them at once; the ⋯ menu
has Edit where an app takes them. Text, code, Markdown and HTML stay in amux's editors.

**CSV keeps its values.** A plain open turns `01234` into `1234` and rounds a 20-digit id, and
GridCraft's Save makes a workbook. So amux opens a CSV through the app's page API, checks that what
the app would write holds the same cells, reopens it with every value as text when it does not, and
falls back to the built-in table when neither is exact (`tool_csv_opened` with `as_text`,
`tool_csv_not_exact`). A save writes CSV to the same file with its line endings kept.

## Apps: every app, each opt-in

Owner, 2026-12-23: "a view so that I can see all of the applications ... Make sure that it has
Blender as an example and these should all be opt-in installs".

- The Craft tab's home has a Make | Apps switch. Both list the same things in the same groups and
  order (`_CRAFT_KINDS` in app.js: Documents, Design, Photo and video, Sound, 3D and technical, For
  workers). Apps shows every registry app with its state and Install or Remove. Make shows what is
  installed as tiles, and offers the rest of each group under them, one tap to install.
- Two kinds are part of amux and need no install: Signatures (`docs/design/signatures.md`) and Draw,
  whose drawings are files in the Draw tab's default folder. `builtin: true` marks them.
- `~/.amux/tools/chosen.json` is what this machine chose. Only `POST`/`DELETE
  /api/tools/{id}/install` writes it, and never for a worker (403 `tools_owner_choice`). Install
  runs `sync.py --only <id>` in the background; Remove runs `sync.py --remove <id>`, which takes the
  builds and state entry and keeps `~/Craft/<id>`.
- A running install says how far it is. `sync.py` writes its step to `tools/progress/<id>.json`
  (waiting, finding, downloading, checking, unpacking, starting; which build of how many; a
  download's bytes and total), `GET /api/tools` returns it as `progress` while `installing` is true,
  and the card draws one bar per build. Only a download has a percentage: the total is the host's
  Content-Length, and with none the card shows the bytes so far.
- The installer installs only chosen apps (unless `--only` or `AMUX_TOOLS_APPS` says otherwise). A
  machine with no list seeds it from what is already installed (`tools_chosen_seeded`), so an
  existing machine keeps its apps and a new one starts empty.
- A worker cannot install an app nobody chose: the proxy refuses and names Craft > Apps
  (`tools_install_not_chosen`). Install on first use still covers a chosen app the sync has not
  reached.

## Vendor downloads (Blender)

An entry with `"source": "download"` is a vendor's own release, which amux never builds (`plan`
skips it). Its `download` block names the vendor's index, the series and version patterns, the
published sha256 file and the file for each machine. The installer takes the newest series that
has this machine's file, refuses it unless its sha256 matches the vendor's, mounts the dmg (macOS)
or unpacks the tarball (Linux), checks that `--version` names the release, and switches
`<id>/app/current`. Blender is the first: workers run it headless (`Blender -b`), and the Apps card
shows the path. It has no browser build, so Make and Files do not offer it.

## Staying current

Each app is pinned to one commit, in `pins` in `tools/registry.json`. The builder builds that commit
and the installer installs it. An app with no pin is neither built nor installed. A Craft app's page
runs on the dashboard's own origin, so its code can act as the signed-in person; until the apps have
an origin of their own, no upstream change arrives unread (`mixpeek-security`, 2026-12-25).

To move a pin: `scripts/tools/amux_tools.py behind [ID]` prints the newest release and the page with
the diff. Read it, change the pin, and say in the commit what was read. The first pins (2026-12-25)
are the builds the owner's Mac already ran. They were recorded, not reviewed. Blender is a desktop
program from its maker's own release and never runs in the dashboard, so it has no pin.

A pinned build that fails its check is logged
(`tool_install_failed`) and the working build stays. A commit that is already built is skipped, and
an artifact that expired (90 days) is rebuilt by the next plan, so a quiet app is still installable.

Verdicts: `tools-sync.log` (`tool_installed`, `tool_build_pending`, `tool_install_failed`,
`tool_resolve_failed`, `tools_sync_done` with counts), `tools-mcp.jsonl` (`tools_app_started`,
`tools_call`, `tools_call_failed`, `tools_app_stopped`), and the builder's run summary.

## Collaboration

The file is the shared object. A worker edits it headless through `craft_call` (`open_file`, edits,
`save_file`); the owner opens the same file from Files and edits it in the browser build. Each save is
checked against the version it started from (ETag on `PUT /api/file`; `save_file`'s own on-disk
check on the worker side), so neither silently replaces the other: the loser is told and reloads.
FigCraft also has a live co-editing server (`figcraft-server`, preview, link-is-access); wiring it in
is a later step, after the file loop is proven.

## Switches

- `AMUX_TOOLS=1` (server.env, or global in the Scope tab; off by default): the server runs the
  installer itself, two minutes after it starts and then every six hours, one run at a time
  (`runtime_jobs/tools_sync.rs`, job `tools-sync`). It runs the first `scripts/tools/sync.py` it
  finds in `AMUX_REPO_DIR`, `~/Dev/amux`, `/usr/local/share/amux` (the Docker image) or
  `~/.amux/tools/lib`. `/health` has `tools`: `{"enabled": false}` when off; when on, whether a run
  is going, the script, and the last run's verdict (`tools_sync_ok`, `tools_sync_failed`,
  `tools_sync_timeout`, `tools_sync_no_script`) with the counts from `state.json`. The switch is
  read on each 10-minute tick, so turning it on needs no restart. A machine that also runs the
  installer from a schedule is safe: the second run steps aside (`tools_sync_busy`).
- `AMUX_TOOLS_APPS=<id,id,...>` (server.env, or global in the Scope tab): the apps this machine
  keeps. The server's run passes it to the installer (`tools_sync_apps_subset`), so a Scope tab
  value takes effect at the next run with no restart. Unset means every app in the registry; an
  app outside the list still installs the first time a worker calls it.
- Install on first use: a `craft_tools` or `craft_call` on an app that is in the registry but not
  installed runs the installer for that app alone (`AMUX_TOOLS_INSTALL_TIMEOUT_S`, default 900),
  then answers. A failure returns the installer's own reason and is not retried for 10 minutes.
  `craft_apps` lists the apps that install this way. Verdict `tools_install_on_demand` in
  `tools-mcp.jsonl`.
- `AMUX_TOOLS_MCP=0` (scope): never register the proxy. Removing `craft` in the MCP tab is respected;
  `AMUX_TOOLS_MCP=1` puts it back.
- `AMUX_TOOLS_IDLE_S`, `AMUX_TOOLS_CALL_TIMEOUT_S`: the proxy's idle stop and per-call limit.
- `AMUX_TOOLS_RATE`: the installer's download cap.
- An entry's `"enabled": false` in the registry drops it from builds and installs.

## Reuse for other apps

Any outside app with a CLI or a browser build fits the same registry: give it an entry, and if its
build differs, a `cli_package`/`web` override. The builder, installer and proxy read only the
registry, so a second family of apps needs no new code unless its packaging is new.

## Not done yet

- Live co-editing through `figcraft-server`.
- An app's `handoff` (a file that belongs to another app) is shown, not yet routed.
- Craft Anything (`craft-anything`) studies other software and edits no files: its entry has
  `"kinds": ["cli"]` (no browser build) and `"files": false`, so workers get it through `craft`
  (`craft_call`, with `--deep` for Ghidra) and the Craft tab and Files leave it out. Its Ghidra
  engine is installed by its own `engines_install` tool into its own folder.
