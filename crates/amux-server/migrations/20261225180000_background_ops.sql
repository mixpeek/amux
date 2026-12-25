-- Background operations (api/ops.rs, docs/design/background-operations.md): work
-- that outlives the request that asked for it. One row per operation, read by
-- the Notifications panel and pushed to every open page through the `ops:all` room.
CREATE TABLE IF NOT EXISTS _amux_ops (
    id              TEXT PRIMARY KEY,
    kind            TEXT NOT NULL,             -- a row of ops::KINDS
    key             TEXT NOT NULL,             -- what it works on; one live operation per (kind, key)
    title           TEXT NOT NULL,
    open            TEXT NOT NULL DEFAULT '',  -- dashboard hash that shows it
    params          TEXT NOT NULL DEFAULT '{}',-- what a retry runs with; never sent to a page
    phase           TEXT NOT NULL,             -- queued | running | waiting | applied | failed | cancelled
    note            TEXT NOT NULL DEFAULT '',
    done            INTEGER,
    total           INTEGER,
    attempt         INTEGER NOT NULL DEFAULT 0,
    max_attempts    INTEGER NOT NULL DEFAULT 1,
    next_attempt_at INTEGER,                   -- unix ms, while waiting
    error           TEXT,
    result          TEXT,
    actor           TEXT NOT NULL,
    interaction_id  TEXT,                      -- the press that started it
    created_at      INTEGER NOT NULL,          -- unix ms
    updated_at      INTEGER NOT NULL,
    finished_at     INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_ops_live ON _amux_ops(kind, key) WHERE finished_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_ops_updated ON _amux_ops(updated_at);
