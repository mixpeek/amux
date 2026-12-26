-- The priority set on a change (api/pipelines_priority.rs, docs/design/pipelines.md): one row for
-- each request id or patch-id. ~/.amux/pipelines/priority.json is a copy for the land scripts, and
-- a raise in it counts only when this table agrees.
CREATE TABLE IF NOT EXISTS release_priority (
    key     TEXT PRIMARY KEY,
    state   TEXT NOT NULL,              -- first, high, normal, low
    set_by  TEXT NOT NULL,
    set_at  REAL NOT NULL,              -- unix seconds
    why     TEXT NOT NULL DEFAULT ''
);
-- Every change of it, append-only.
CREATE TABLE IF NOT EXISTS release_priority_log (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    at      REAL NOT NULL,
    set_by  TEXT NOT NULL,
    keys    TEXT NOT NULL,              -- a JSON list
    worker  TEXT NOT NULL,
    old     TEXT,
    new     TEXT,
    why     TEXT NOT NULL DEFAULT ''
);
