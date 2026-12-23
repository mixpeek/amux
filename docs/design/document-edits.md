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
