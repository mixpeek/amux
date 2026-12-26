-- The Ledger tab's read models (api/ledger_view.rs, docs/design/ledger-tab.md).
-- Neither table is a second record: both are computed from `_amux_ledger` by
-- runtime_jobs/ledger_rollup.rs and can be deleted and rebuilt from it.
--
-- One row per hour, actor, category, trust and verdict. The ledger grows by
-- about 140,000 rows a day, so the tab's totals read these instead of it.
CREATE TABLE IF NOT EXISTS _amux_ledger_rollup (
    hour     INTEGER NOT NULL,  -- epoch milliseconds, the start of the hour
    actor    TEXT NOT NULL,     -- as the tab names them: worker:<w>, owner, member:<email>, system:<job>, anonymous
    category TEXT NOT NULL,     -- ledger_words::CATEGORIES
    trust    TEXT NOT NULL,     -- proven | named | none
    verdict  TEXT NOT NULL,     -- ok | blocked | warned | failed
    n        INTEGER NOT NULL,
    PRIMARY KEY (hour, actor, category, trust, verdict)
) WITHOUT ROWID;

-- What has been counted: every ledger row with lo < seq <= hi.
CREATE TABLE IF NOT EXISTS _amux_ledger_rollup_state (
    id    INTEGER PRIMARY KEY CHECK (id = 1),
    hi    INTEGER NOT NULL,
    lo    INTEGER NOT NULL,
    lo_ts INTEGER               -- epoch milliseconds of the oldest counted row
);

-- The ledger rows that were refused, or would have been. A partial index on
-- the ledger would hold the writer for a scan of millions of rows at start.
CREATE TABLE IF NOT EXISTS _amux_ledger_stops (
    seq INTEGER PRIMARY KEY,    -- _amux_ledger.seq
    ts  INTEGER NOT NULL        -- epoch milliseconds
);
CREATE INDEX IF NOT EXISTS idx_amux_ledger_stops_ts ON _amux_ledger_stops(ts);
