-- Who changed what in a document (api/doc_edits.rs, docs/design/document-edits.md):
-- one row per place one actor changed in one burst of edits. Append-only.
CREATE TABLE IF NOT EXISTS doc_edits (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    path          TEXT NOT NULL,
    burst         TEXT NOT NULL,              -- the edits made together share it
    started_at    REAL NOT NULL,              -- unix seconds
    ts            REAL NOT NULL,              -- unix seconds, the burst's last edit
    actor         TEXT NOT NULL,              -- owner, member:<email>, worker:<name>, app:<id>, unattributed, anonymous
    proven_by     TEXT NOT NULL,
    claimed       TEXT,
    on_behalf_of  TEXT,
    via           TEXT NOT NULL,              -- room, doc_edit, save, restore, upload, disk
    trace_id      TEXT,
    request_id    TEXT,
    doc_kind      TEXT NOT NULL DEFAULT 'text', -- what the document is: text, or an app's own (sheet, slides)
    line          INTEGER,                    -- text only
    at_utf16      INTEGER,                    -- where line starts, in UTF-16 units; text only
    kind          TEXT NOT NULL,              -- inserted, replaced, removed; op for an app's operation
    op            TEXT,                       -- an app's operation, opaque JSON; NULL for text
    before_text   TEXT,                       -- whole lines; NULL when withheld
    after_text    TEXT,
    truncated     INTEGER NOT NULL DEFAULT 0,
    redactions    INTEGER NOT NULL DEFAULT 0,
    withheld      TEXT,
    prev_authors  TEXT NOT NULL DEFAULT '[]', -- whose text it removed: [{actor, proven_by, chars}]
    into_authors  TEXT NOT NULL DEFAULT '[]', -- whose line an insertion went into
    prev_worker   TEXT,                       -- the worker among them, if any
    prev_worker_proven_by TEXT
);
CREATE INDEX IF NOT EXISTS idx_doc_edits_path ON doc_edits(path, id);
CREATE INDEX IF NOT EXISTS idx_doc_edits_actor ON doc_edits(actor, id);
CREATE INDEX IF NOT EXISTS idx_doc_edits_ts ON doc_edits(ts);
CREATE INDEX IF NOT EXISTS idx_doc_edits_prev_worker ON doc_edits(id) WHERE prev_worker IS NOT NULL;
CREATE TRIGGER IF NOT EXISTS doc_edits_append_only BEFORE UPDATE ON doc_edits
BEGIN SELECT RAISE(ABORT, 'doc_edits is append-only'); END;

-- Who wrote each run of a document's text, at one version of it. Lengths and
-- names only, never text. One row per file, replaced as the file changes.
CREATE TABLE IF NOT EXISTS doc_authorship (
    path     TEXT PRIMARY KEY,
    version  TEXT NOT NULL,                   -- sha256 of the text
    spans    TEXT NOT NULL,                   -- {who: [author], runs: [[length, who index]]}
    ts       REAL NOT NULL                    -- unix seconds
);
