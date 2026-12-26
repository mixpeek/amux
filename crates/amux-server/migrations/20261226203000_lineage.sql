-- What was made from what, and what holds what (api/lineage.rs). A parent is an artifact's id, or
-- `outside:<sha256>` for a file that came from outside amux. Times are unix seconds.
CREATE TABLE IF NOT EXISTS _amux_lineage (
    child  TEXT NOT NULL,
    parent TEXT NOT NULL,
    how    TEXT NOT NULL,
    by     TEXT NOT NULL,
    trace  TEXT,
    at     INTEGER NOT NULL,
    PRIMARY KEY (child, parent, how)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS _amux_lineage_down ON _amux_lineage (parent, child);
