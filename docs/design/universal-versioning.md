# Universal versioning

Research and recommendation, 2026-12-19. Asked by Ethan: "the best way to do universal
versioning across every asset that gets created in amux across the files."

Status: phase 1 built (2026-12-19): file viewer saves, markdown editor saves (one
version per editing session: saves by the editor within 5 minutes update one version),
uploads, deletes and restores keep versions; History in the file viewer lists and restores them;
`amux history` / `amux restore` in the CLI. Phase 2 built the same day for worker
writes: a file tool's write (Edit, Write, MultiEdit, NotebookEdit, from the PostToolUse
report the status hook already sends), a file a Bash command wrote (from the
observed-edits hook), and every `amux memory` write (content, append, curate). Worker
writes skip build output and caches and can be turned off with
`AMUX_VERSIONS_WORKER_WRITES=0`.

Provider coverage (2026-12-20): Claude workers report file tools through
`hook-report.sh`; Codex and Gemini workers report through the passive status hook
(`native-status.py`), which sends only the absolute paths a finished file tool wrote
(`tool.paths`): Codex `apply_patch` (its own tool or a shell heredoc, read from the
patch headers), Gemini `write_file` / `replace`, Claude `Write` / `Edit`. Gemini
workers now get that hook (`AfterTool` and its other edges, mapped onto the shared
names) and the native status launch. An isolated worker's edges stay status only and
are not versioned.

Pre-image of a worker's edit (built 2026-12-20): on PreToolUse the passive status hook
(`native-status.py`, installed for Claude, Codex and Gemini) stores the file's current
bytes as a blob before the tool runs and names it on the edge; the server adds it as a
`pre_image` version ("before an edit by <worker>") ahead of the post-edit version. The
hook and `never_store_reason` read one list, `scripts/hooks/version-never-store.toml`
(credential files, secret stores, build dirs); the server installs it beside the hook,
and a hook that cannot read it keeps nothing and logs `pre_image_rules_unreadable`. It
also skips files over 20 MB and isolated workers. A subagent's edit sends its files on an
edge of their own (`files_only`), because its lifecycle never moves the lane's status. A pre-image whose edge arrives after a
newer version was already recorded is not put on top (`pre_image_not_recorded` counts
it as `late`), and a subagent's PreToolUse edge is not delivered; both blobs are swept.

Retention and pinning: built 2026-12-20 (see Retention).

Records (phase 3, built 2026-12-20): every journaled change to a CRM contact, account
or deal, a calendar event, a schedule, an outbound request or a memory now carries the
row as it stood after the change (`payload`, read in the same transaction when the
writer sent none; `db::RECORD_TABLES`), and `_amux_state_events.actor` names who made it
(the actor of the interaction the write ran under; NULL for a background write, never a
guess). Cards already sent their own snapshots. Outbound requests now journal their
create, edits, decisions and sends. `GET /api/record-versions?asset=<kind>:<id>` lists a
record's versions newest first, with `without_snapshot` counting older changes that
cannot be restored. `POST /api/record-versions/restore {asset, event}` puts a row back
(or recreates a deleted one); it is owner only, and an outbound request restores only
its words and only while it is held, so a restore cannot move a message past the
owner's decision. Logs: `record_restored`, `record_restore_failed`,
`record_versions_unread`.

Older histories (item 7, built 2026-12-20): the daily `versions-sweep` job first copies
worker memory's `.history/<worker>-<time>.md` and each HTML app's
`.snapshots/<time>-<reason>/` (`index.html`, `page.db`) into the store, read only and
idempotent (`import_version`: same bytes, time and source are kept once). Imported
versions take a `seq` below every existing one, so the newest version stays the newest,
and they are thinned by the same retention. The old directories are never changed or
deleted. One line per pass: `version_legacy_imported` (considered, added, failed per
store); a file that cannot be read logs `version_import_failed`. Email drafts are not
imported: a held email's `edits[]` keeps every earlier body inside the approval itself,
which is the record the Outbound view shows, and copying those bodies in as versions of
the approval's JSON file would name the wrong asset.

Folder watcher (item 8): deferred. Every write a worker makes through a file tool
(Claude, Codex, Gemini) or a shell command the observed-edits hook sees is already
versioned, as are dashboard saves, uploads, deletes and `amux memory`. A watcher would
add FSEvents over every worker directory on a machine that already runs at about two
loads per core, and its first job would be telling build output, caches and secrets
apart from work, which the hooks get for free from the tool call. What decides it: a
count of files changed under a worker's directory during a turn with no version row
for that change. When that count is a real share of a worker's edits, build the
watcher scoped to those directories; until then it would cost more than it keeps.

## Summary

Every write in amux should leave the previous content recoverable, with who wrote it and
when, through one store and one History panel. The recommendation is two choke points
and one shared store:

1. **Files** (anything on disk: worker output, file viewer saves, uploads, deletes,
   memory files, pages): a content-addressed object store at `~/.amux/objects/`
   (SHA-256, gzip) plus one index table, `versions` in `~/.amux/objects/versions.db`.
2. **Database rows** (cards, CRM, calendar, schedules, outbound, memories): the existing
   `_amux_state_events` log, extended to every entity type with an actor column. It
   already records the post-change row for cards and workers; the previous version is the
   previous event.
3. **One read and restore surface** over both: `GET /api/versions?asset=<key>`,
   `GET /api/versions/<id>`, `POST /api/versions/<id>/restore`, one History panel in the
   dashboard, `amux history <asset>` in the CLI. A restore writes a new version; history
   is never rewritten.

This adds no ninth primitive. Versioning becomes a property of two primitives that exist
already: the filesystem and the database write path (`db::write`).

## What exists today

Measured on origin/main `29bc24555`. amux has no shared versioning helper. Six features
each wrote their own history, and most assets keep none.

| Asset | Prior content kept? | Restore? |
|---|---|---|
| Board cards | Yes, post-change snapshot in `_amux_state_events.payload` (`db/board_store.rs:2355`); `issues.log` summarises edits | Undelete and unarchive only. History readable through `/api/why/task/<id>`, no version restore |
| Files saved in the file viewer | **No.** `put_file` writes temp + rename (`api/file_viewer.rs:942`). The UI says "Saving does not keep earlier versions" outside git | Git history only (`/api/file/history`) |
| File delete (`/api/fs/delete`) | **No.** Hard delete (`api/fs.rs:3432`) | None |
| Files workers write (Edit/Write, Bash renders) | **No.** `worker-files/<w>.json` indexes paths and counts, no content. Old strings survive only inside gzipped transcripts in `~/.amux/traces/` | None |
| Worker memory (`~/.amux/memory/<w>.md`) | Only `curate` copies to `.history/`; `content` and `append` overwrite | None |
| `_amux_memories` rows | No. `content` overwritten, `version` bumped (`db/memories.rs:173`) | None |
| Pages (Apps tab) | Yes. `.snapshots/<ts>-<reason>`, newest 30 (`api/pages.rs:704`) | Yes, `POST /api/pages/<n>/restore` |
| Schedules | Field-level old/new in `schedule_audit` | Audit view, undelete |
| Held emails | Yes. `edits[]` with before text in the approval JSON (`api/email_approval.rs:827`) | No route |
| Outbound (non-email) | No. A worker edit overwrites the body (`api/outbound.rs:1017`) | None |
| CRM contacts, calendar events | No. Patch in place; delete soft | None |
| Map pins | Yes. Full before/after JSON (`api/map_store.rs:174`) | List only |
| Done lines | Yes. Full set per revision | Yes |
| Dictation | One level of undo (`prev_text`) | Undo AI edit |
| Scope rules and env files | Ledger row with SHA-256 before and after, no content | None |
| Vault secrets | No, by design. Rotation drops the old value | Must stay this way |

Two generic mechanisms exist and are the right foundations:

- `_amux_state_events` (rev, entity_type, entity_id, mutation, at, payload). Every write
  through `db::write` emits one. Payload is filled for `task` and `worker` only; calendar,
  CRM and memories emit `payload: None`. It has no actor column (`api/why.rs:316` matches
  attribution by time against the request log).
- `_amux_ledger`, append-only and hash-chained, with actor and input/output **hashes**.
  It proves a change happened and who made it. It cannot give the old content back.

The cost of the gap shows up on disk: **248 hand-made `.bak*` / `.stale*` copies** sit in
`~/.amux` (`server.env.bak-mi4933`, `sessions/*.meta.json.bak-crosslink-*`, and so on).
Workers and the owner version by hand because nothing does it for them. The restic backup
runs daily with 7 daily snapshots, so an edit made and overwritten within a day is gone.

## Options considered

| Option | Verdict |
|---|---|
| **A. Content-addressed object store + SQL index** (git's object model without git's index) | **Recommended for files.** Dedup is free, binary decks and PDFs are fine, writes are one rename, no lock shared across workers, attribution is a column |
| B. One shadow git repo for all of `~/` or `~/.amux` (`git --git-dir=... --work-tree=/`) | Rejected as the store. One `index.lock` for dozens of concurrent workers is the shared-checkout contention this repo already fights; poor with large binaries; `git gc` on a 10 GB+ repo stalls the box. Keep git as the history for files inside real repos and read it as one more source |
| C. APFS local snapshots / Time Machine | Rejected. Machine-wide, hourly at best, no attribution, macOS only (cloud and Linux boxes run the same server, per the single-codebase rule) |
| D. Per-table SQLite temporal triggers (SQL:2011 style `_history` tables) | Rejected. One trigger and history table per table drifts with every migration; `db::write` already funnels every write through one place |
| E. restic as versioning | Keep for disaster recovery only. Daily granularity, no per-asset view, no attribution |
| F. Full event sourcing (state derived from the log) | Out of scope. `db/replay.rs` already checks state_events against live tables, which gives the audit benefit without inverting the data model |

Prior art the design borrows from: git objects (content addressing, immutable blobs),
restic and borg (chunk dedup, retention policy "keep last N, daily D, monthly M"), Google
Docs and Dropbox (restore creates a new version, history is linear and never rewritten),
Figma (named versions pinned beyond retention).

## Design

### Asset key

Every versioned thing gets one string key, so one API serves all of them:

```
file:/abs/path            page:<name>          memory:<worker>
task:<ID>                 crm:<PPL-n>          event:<EVT-n>
schedule:<SCHED-n>        outbound:<OUT-n>     email-approval:<id>
```

### Store

- `~/.amux/objects/<aa>/<sha256>.gz`: immutable blobs, written temp + rename, never
  edited. Built with gzip (`flate2`, already a dependency); zstd is a later swap if
  the store grows enough for its ratio to matter. Identical content across files, workers and time is stored once.
- `~/.amux/objects/versions.db`, table `versions`, beside the blobs (built that way
  instead of a table in amux.db: the index and the blobs it points at are then backed
  up and pruned together, and capture stays off amux.db's single writer thread):
  `id, asset, seq, blob_sha256 (or NULL for a row payload kept in
  state_events), size, actor, actor_kind (worker|owner|member|system), source
  (viewer|edit_tool|bash_watch|upload|delete|restore|api), reason, parent_id, at, pinned`.
  `seq` is monotonic per asset; `parent_id` makes restore lineage explicit.
- `_amux_state_events`: add `actor` and fill `payload` for every entity type. Row assets
  use this directly; `versions` only needs to index them for the shared listing.

### Capture points

| Source | Hook | What is stored |
|---|---|---|
| File viewer save, upload | `put_file` and upload handlers, before the rename | Pre-image if not already stored, then the new content |
| File delete | `/api/fs/delete` | Content moved into the store before unlink; the version row marks `deleted` |
| Worker Edit/Write/NotebookEdit | The existing PostToolUse hook already reports the path; the server reads the file and stores it. A PreToolUse leg stores the pre-image the first time a path is seen | Every state the worker produced, attributed to the worker |
| Bash renders (pdf, pptx, png, mp4 written by scripts) | FSEvents (macOS) / inotify (Linux) watcher on worker folders, same exclusions as `api/artifacts.rs` (dot-dirs, `node_modules`, `target`, nested repos) | New hash on change; attributed to the worker whose folder holds it, labelled `bash_watch` so place-based attribution stays honest |
| Memory `content` / `append`, pages, held emails, outbound edits | Replace each feature's private history with a call to the shared helper | Same as today where history exists; new where it did not |
| DB rows | `db::write` | Post-change payload plus actor in state_events |

Files inside a git repo are captured the same way. Git still serves committed history; the
store adds the uncommitted states, which are exactly what the shared-checkout incidents in
CLAUDE.md lose (a peer's half-edit overwritten, a graft reverting lines).

### Never stored

- Vault values and anything under `~/.amux/vault/`. The ledger keeps hashes, as today.
- `server.env` and credential files: hashes only, matching scope writes today.
- Files over a size cap (default 100 MB, `AMUX_VERSIONS_MAX_BYTES`): hash and size recorded,
  content not kept, and the version row says so.
- Build output and caches (the exclusion list above).

### Retention

Per asset: keep every version at first, then one per day, then one per month. The
default days for each tier are `Retention::default()` in `api/versions.rs`. Pinned versions ("name this version") are kept forever. The newest version of a
live asset is never pruned. A daily sweep deletes unreferenced blobs and writes one log
line with counts and bytes freed. Retention values are scope settings, so a worker or
group can keep more.

Built 2026-12-20: the `versions-sweep` job thins each asset before its orphan sweep.
`AMUX_VERSIONS_KEEP_ALL_DAYS` and `AMUX_VERSIONS_KEEP_DAILY_DAYS` are scoped settings resolved for each writer of an asset; the asset takes
the widest, so a worker or group that keeps more keeps more of every file it wrote.
Pinning: `POST /api/versions/pin {path, id, pinned, label}`, `amux history PATH --pin ID
[NAME]` / `--unpin ID`, and a Pin button in each kept version's row of the file viewer's
History (no new row of controls). A pinned version is never pruned and is never folded
into an editor session. Each pass logs `version_retention_pruned`.

Size estimate from the current worker-files index: 12,978 distinct paths, 23,490 recorded
writes, 0.35 GB of current bytes for those paths. Keeping every recorded write is on the
order of 1 GB before compression and dedup. Text compresses 3x to 5x. Videos
and decks dominate, which is what the size cap and the daily thinning are for.

### Read and restore

- `GET /api/versions?path=<p>` (later `?asset=<key>`): versions newest first with
  actor, source, size, `measured`, `n_considered`, `captured_by`, `coverage_since`.
- `GET /api/versions/content?path=<p>&id=<id>`: content. A version id is read only
  through the path it belongs to.
- `GET /api/versions/stats`: rows, assets, distinct blobs, bytes on disk.
- Diff is drawn by the file viewer's existing Diff tab against any kept version.
- `POST /api/versions/restore {path, id}`: writes the old content as a new version, attributed
  to the caller. For a file it goes through the same ETag check as a save.
- Dashboard: one History panel, reused by the file viewer, card detail, Apps page, memory
  tab, CRM contact and outbound draft. On a phone it opens as a sheet from the existing
  `⋯` menu, so no new row of controls is added.
- CLI: `amux history <asset|path>`, `amux restore <version-id>`.

Access follows the asset: a scoped member sees versions of what they can see today.

### Measured fields

Every listing answers with `measured`, `n_considered` and, for files, `captured_by`
(which capture points have ever fired for that path) and `coverage_since` (the first
version's time). An empty history then says "not captured before 2026-12-20", so nobody
reads it as "never changed". The watcher publishes its lag and dropped-event count on
`/api/health/invariants`, so a stalled watcher shows up where people already look
while it is losing versions.

## Rollout

1. **Store and file viewer (built).** Object store, `versions`, capture on viewer save,
   upload and delete. Closes the hard-delete and "saving does not keep earlier versions"
   gaps, which lose the owner's own edits today.
2. **Worker writes.** Edit/Write capture through the hook, memory `content`/`append`,
   outbound edits. History panel in the file viewer and memory tab.
3. **Rows.** Actor column and full payloads in state_events for every entity; History
   panel on cards, CRM and calendar.
4. **Bash renders and migration.** The folder watcher; pages snapshots, memory `.history/`
   and email `edits[]` move onto the shared store (old ones are imported, not deleted).
5. **Retention sweep and pinning.**

Each step ships with a SIGKILL recovery test at its write boundary (a blob written but
no row, a row with no blob) per `docs/harness-recovery.md`: an orphan blob is swept, a
row pointing at a missing blob is flagged on invariants.

Recovery (built 2026-12-20): the `versions-sweep` system job (daily,
`AMUX_VERSIONS_SWEEP_SECS`) deletes blobs no row names and temp files a killed writer
left, once they are older than `AMUX_VERSIONS_ORPHAN_GRACE_S`; a writer
reusing an existing blob refreshes its mtime so the grace covers the row it is about to
add. Each sweep logs `version_orphans_swept` with counts and bytes freed. The invariant
`versions.rows_have_blobs` fails naming any stored version whose blob is gone, and
saving the same bytes again rewrites it (`version_blob_healed`). Tests: a child process
SIGKILLed between the blob and its row (`api::versions::tests::sigkill_between_blob_and_row_*`)
and `e2e/chaos/versions-recovery.mjs` (saves in flight during a real SIGKILL and
restart, orphan sweep through the job, missing blob named and healed).

## Open questions for the owner

1. **Watcher scope.** Watch every worker folder, or only artifact extensions (pdf, pptx,
   html, images, video, docx, xlsx) outside git repos? The second is cheaper and covers the
   documents people mean; the first also catches scripts and data files.
2. **Retention defaults.** The tiers in `Retention::default()`, and 100 MB per file. Higher or lower?
3. **Cloud.** Per-user containers on cloud.amux.io would get the same store inside the
   container. Should their objects also sync to object storage (paid infrastructure)?
