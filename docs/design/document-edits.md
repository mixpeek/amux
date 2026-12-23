# Document edits: people and workers in one file

Owner's goal, 2026-12-23: people and AI workers edit the same documents live through the
merge layer amux already has, and every edit is stored with who made it. That record is
used to train models on what people correct, and to propose policy rules.

Built on realtime rooms (`docs/design/realtime-rooms.md`) and file versions
(`docs/design/universal-versioning.md`). No new store of documents and no new primitive
(Vision A1): these are files, plus the record of who changed them.

## The edit call

A worker used to join a shared document by overwriting it. Now it can edit it:

- `GET /api/doc?path=<abs>` answers `{path, version, length, content, open}`. `version` is
  the text's sha256. `open` says whether the file's room is live; the text is the room's when
  it is, including what was typed a moment ago and is not on disk yet.
- `POST /api/doc/edit` takes `{path, version?, edits: [...]}`. An edit is
  `{find, replace, all?}`, or `{start, end, text}` with UTF-16 offsets into that version.
  All of them are made or none is.

A `version` that is no longer the newest merges: the edits are moved over what changed since
(`api/doc_merge.rs`). An edit is refused with 409 when the text it changes is gone
(`target_gone`), is there more than once (`target_not_unique`), or is a range in a version
amux no longer has (`version_unknown`). Every refusal carries the current text and version.

The room's Yjs doc takes the edit when the file is open, and pages see it at once. When it is
not open, the same code opens the file, merges and saves. The file is on disk before the call
answers.

**Who.** `ledger::principal` decides: the owner's credential, a member's session, or a
worker's own token. A name in a header or a body is kept as `claimed` and the actor is
`anonymous`. A worker's `on_behalf_of` is the person whose message it is working on, the same
source its commits use (`api/agent_commit.rs`).

**Access** is the file routes' own: `rt::room_access` (path rules, member scope, files that
run code) and the worker folder boundary (`capabilities::fs_gate`).

**Presence.** While the file is open, a read or an edit shows for 8 seconds in the page's
status line ("Live · gtm is editing").

CLI: `amux doc read <file>`, `amux doc edit <file> --version V --find X --replace Y`, or
`--edits-stdin` with JSON.

## A whole file written from an older read

A worker that writes the file directly (a script, a redirect) may be working from a read made
before someone typed. The room used to take that file as the newest text and delete what was
typed, from every page and from disk.

Now each open document remembers what its file held for the last 30 minutes. A file found
changed on disk is compared with those texts. When it shares more lines with one from before
something was typed than with the newest, it was written from that older read, so only what the
writer changed since is taken and the typed text stays. The log says
`rt_y_stale_write_merged`, and `/api/debug/rt` counts them (`y_stale_writes_merged`).

- A document someone typed in is watched for those 30 minutes after its last page closes.
- A writer known to have had the newest text is taken at its word: a save that named its
  version, a restore, an upload over the file, and a file tool that edits in place (the status
  hook reports the bytes it started from).
- A script that read the newest text and deleted a person's fresh line looks the same as one
  that never saw it. The line stays. To delete it, use the edit call.
- The memory is the server's: a restart forgets it, and a stale write after that is taken whole.
  File versions still hold what it replaced.
- `AMUX_DOC_STALE_GUARD_MINS` sets the 30 minutes; 0 turns this off.
