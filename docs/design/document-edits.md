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

## The record

`doc_edits` (migration `20261224110021_doc_edits`) holds one row for each place one actor changed in one burst.
Edits by one actor join until a 3 second pause; an edit call, a save and a change found on disk
are each their own. A row has the file, when, who and what proved it, `on_behalf_of`, the trace
and request ids, `via` (`room`, `doc_edit`, `save`, `restore`, `upload`, `disk`), the line, the
whole lines before and after, and `previous_authors`: who wrote the text it removed.
`inserted_into` names whose line an insertion went into.

**Who wrote the old text.** The room keeps an author for every run of the text. Between opens
it is kept as lengths and names (`doc_authorship`). For a file with none, or changed since, the
kept file versions say who wrote what, which covers the files workers have written directly;
`proven_by` then reads `file_version:<how>`. A change found on disk is named by the worker's own
status hook when it reports within seconds (`worker_hook:<tool>`), and is `unattributed` otherwise.

**Reading it.** `GET /api/doc/edits?path=` or `?actor=` (newest first, `measured`,
`n_considered`, `pending`). `corrections=1` gives only a person changing or removing text a
worker wrote. In code that is `doc_edits::corrections(conn, after_id, path, limit)`, oldest first
and resumable by id, for a decision record to read. "A person" is only the owner's credential or
a member's session.

**What is never kept.** Text of a file the version store never keeps (vault, credential files),
and text inside a private key block: the row stays and `withheld` says why. Other secrets are
masked by the message redactor. Each side is cut at 32 KB.

**Bounds.** Append-only: a trigger refuses UPDATE. `AMUX_DOC_EDITS_RETAIN_DAYS` (365) prunes by
age. `AMUX_DOC_EDITS=off` records nothing, and the read says so.

**Not recorded.** A worker writing a file directly while no page has it open: file versions
have it, and authorship is read from them.

## Who is who

Each person or worker in an open markdown file has a caret and selection in one colour, their
name beside it while it moves, and an initial (the robot icon for a worker) in the margin of
their line and in the status line. On a phone the name shows in the status line instead of over
the text. Name, colour and `is_worker` come from the server.

Undo in a live document takes back this page's own edits (`Y.UndoManager`).

**Members.** A member with Global access edits like the owner. A member whose access is one
group or worker can open the file and watch: `rt::room_access` gives any non-global scope read
only, the same as the file routes (`org::authorize_local_member_request`: GET only).
