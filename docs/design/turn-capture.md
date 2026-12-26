# Turn capture: keep what is needed to run any turn again

Owner, 2026-12-24: "We want to set everything up so that were collecting everything and all the
foundations are ready so we can do the vertical/casual agent replay or whatever at any time."

amux keeps the starting state of every worker turn. Later, a turn can be rebuilt and run again
with a different model, prompt or first action, and the results compared. This records and
rebuilds. It does not run or grade anything.

Vision: A1 (no new primitive: a property of Workers, beside Versions), A3, A4, A5, A9, A12.
Code: `api/turn_capture.rs` (rows, routes), `api/replay_store.rs` (files).

## Why a turn

`task_episodes` keeps the start of each board card attempt. In the week to 2026-12-24 it had rows
for 10 of the 103 workers with conversations, because most workers have no board. Of 5,377 rows,
118 had a clean start, a timely capture, a conversation id and a transcript. Uncommitted files
were counted and never saved. Every worker has turns: about 2,400 a day from 59 workers.

## What is kept

| Part | Where | Notes |
|---|---|---|
| System prompt, tool definitions, messages, tool results, each request's message list | The provider's transcript and the trace archive | Already there for Claude. Codex keeps its base instructions. Nothing is copied |
| Files that differ from the last commit shared with the remote | `~/.amux/replay` | Local commits, edits, deletions, untracked files; at the start and the end of the turn |
| Settings layers and worker memory | Hashes in the row | Layers hold credentials |
| amux build, model, time zone, other workers mid-turn in the checkout | The row | |
| What people decided about the result | `decision_records` | See `training-record.md` |

Not kept, and named in the manifest: credential files, files over 20 MB
(`AMUX_REPLAY_MAX_FILE_MB`), nested repositories. Ignored files such as installed packages are not
listed. Running programs, outside services and people cannot be kept.

## Which turns count

`GET /api/replay` (`amux replay status`) counts a turn as restorable when its files were read
within 30 seconds of the start, its conversation is known, and it did not begin while another
turn was running. Every other turn is counted by the reason that rules it out. Turns in a
checkout other workers were using at the time are counted apart: their files are true, and the
outcome may not be theirs alone.

Reading a large checkout takes seconds (14 on the mixpeek checkout at a load of 100), so one
reading serves every worker in it, and the next waits ten times as long as the last one took,
thirty while the host is critical. A reading from before a turn ended is never given to a later
turn: that turn says `too_soon` and keeps no files. A checkout read in under two seconds is read
for every start and end. (2026-12-25: 8 of the first 19 starts lacked the last turn's edits.)

## Opening one

`amux replay open <turn>` writes a new folder under `~/.amux/replay/opened`: `workspace/`,
`conversation.jsonl` up to and including the message, and `turn.json`. The workspace holds the
base commit alone, with no later commits and no remote, so a replayed worker cannot read the
answer. Nothing is started. The folder is removed after a week.

A replay must run without credentials and without network beyond the model. amux does not enforce
that yet (`AMUX_CLI_SANDBOX` reports only), so an opened folder is not a sandbox. An approval
given to the original turn is not an approval for a replay.

## Limits and control

- `AMUX_REPLAY_CAPTURE=0` at any scope turns it off. An isolated worker is never
  captured, whatever its settings say (A9; owner, 2026-12-24).
- `AMUX_REPLAY_MAX_GB` (50). At the cap, or under 20 GB free, rows go on and files stop, and
  `status` says so. Nothing is deleted to make room.
- `POST /api/replay/forget {"turn"}` or `{"worker"}`, the owner's alone, deletes rows and files.
- Files are stored as they were, readable by this user only, and never leave the machine. Anything
  exported has to be masked first.

## Not built

- Running a replay in an enforced sandbox, and a grader tied to the real outcome. Both depend on
  the workflow, so they wait for the first one.
- The exact files in the middle of a turn. The start, the end and file-tool pre-images
  (`universal-versioning.md`) bound it.
