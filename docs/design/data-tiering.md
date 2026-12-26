# Data tiering

Where amux keeps its data, how long, and how it becomes training data. Owner, 2026-12-25:
keep SQLite, keep old data usable in the app "just slower", fit offline sync, rmux, more than
100 agents with people beside them, and later training of models for one workflow or industry.

Related: `realtime-rooms.md` (yrs), `document-edits.md`, `training-record.md` (consent and export).

## Three kinds of data

| Kind | Examples | How two writers merge | Where |
|---|---|---|---|
| State | cards, CRM, settings, leases | `rev` check; the loser is told | `amux.db` |
| Record | ledger, policy receipts, messages, decisions, document edits | append only | `amux.db` |
| Event logs | request log, session events, state events, token costs | append only | `amux-history.db` |
| Shared documents | markdown, notes, drawings | yrs | the file, or `rt/docs/` |

The board stays off CRDTs (`.claude/rules/ethos.md`, Decisions).

## What can move to the history file

A table moves only if no trigger in `amux.db` is on it or names it. A SQLite trigger cannot
reach another file. `scripts/split-history-db.py` checks this and refuses.

| Table | Why it stays in `amux.db` |
|---|---|
| `_amux_ledger` | its append-only guards, legal holds and prune gate are triggers |
| `_amux_policy_receipts` | each insert writes its ledger row by trigger |
| `cmd_history` | message search is filled by trigger |

Moved so far: `token_ledger`, `session_events`, `_amux_state_events`, `_amux_request_log`. The
server attaches the history file on every connection, and SQLite finds a moved table by its
bare name. Ask `db::table_resolves` whether a table exists; `sqlite_master` answers for the main
file alone.

### What went wrong on 2026-12-25

A second split moved the ledger and a restart cut it off. Writes failed until an empty ledger
was made in `amux.db`, which began a second chain at seq 1. `scripts/ledger-rejoin.py` makes it
one chain again. Checkpoints had been signed on the second chain, and the rejoin gives its rows a
new seq and hash. It keeps the old ones in `_amux_ledger_rejoined`, and `/api/ledger/verify`
rebuilds the second chain from the rows to check what was signed. `amux-server-rs ledger-verify
<home>` runs the same check on a copy. `verdict=main_table_in_history` names the condition at each start.

The same day retention was cut to 30 days or less to shrink the file. It deleted 1.37 million
ledger rows (November 16 to 25), messages older than 30 days and policy receipts older than 14.
The settings are back to their defaults, and a copy from December 24 holds the rows.

## Retention

The defaults are in `runtime_jobs/storage.rs`, and `api/ledger.rs` for the ledger. **Do not
shorten one to save space.** What a person decided cannot be collected again. Move or archive
the rows first, and delete only what has been read back from the archive.

## Writes at 100 agents

One thread writes both files, so the split makes `amux.db` smaller to open, copy and back up. It
does not let two writes happen at once. Measured on 2026-12-25 over 25 minutes, slow writes only
(4,468 of them, 771 s of work):

| Write | Share of the time |
|---|---|
| Policy receipt, with its ledger row | 44% |
| Request log batch and its retention | 8% |
| Storage sweep | 8% |
| Maintenance checkpoint | 7% |
| Worker status | 12% |
| Interaction receipts | 9% |

Order of work:

1. Statement journals in memory on the writer (done; a temporary file cost 16 ms at p50).
2. Policy receipts written in batches. A decision to allow need not wait for its receipt; a
   refusal or an approval still does.
3. A second writer thread that owns `amux-history.db`. Event logs then never hold up a card or a
   message. A row there can be lost in a crash after its card was saved, which is acceptable for
   logs and is why the record stays in `amux.db`.
4. A load test with 100 workers and 10 people, as the pass bar: no write waits over 250 ms at p99.

## Archive (not built)

`<AMUX_HOME>/archive/YYYY-MM.db`, one file a month. Copy, commit with `synchronous=FULL`, read
back and compare, and only then delete, in a separate transaction. The ledger is archived as a
prefix of its chain, and its prune anchor then links the archive to what remains.

A draft, `archive-rotation.py`, deletes in the transaction that copies (SQLite does not commit
two WAL files as one) and reads a column `_amux_state_events` does not have. It is not to be
scheduled.

## Training data

Archives become Parquet for analysis on the box. That is not a training set:

- The ledger holds hashes, not text. It proves what happened; it cannot teach.
- The training rows are `decision_records`, `decision_outcomes`, `doc_edits` (a person changing a
  worker's text) and `task_episodes` with their transcripts.
- They leave only through `POST /api/decisions/export`, which checks consent, who decided and the
  model provider's terms. A raw export of these tables would skip all three, so the Parquet job
  must not include them.

## Backup

`amux.db` and `amux-history.db` are each copied under a short write lock and sent to B2 and Bulk
nightly. Do not take such a copy by hand on a busy disk: on 2026-12-25 one held the write lock
for 144 s and 27 writes failed. Continuous WAL backup (Litestream) is planned; it stores data
outside the machine at a cost, so it waits for the owner.
