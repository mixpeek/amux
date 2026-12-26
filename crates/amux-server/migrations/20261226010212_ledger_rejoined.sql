-- Rows a split ledger wrote on a chain of their own before
-- scripts/ledger-rejoin.py moved them to the end of the main one: the seq and
-- hashes each had there. Checkpoints signed on that chain name them, and
-- api/ledger.rs `rejoined` rebuilds it from the rows to check what was signed.
-- The digest of the list is the output_hash of the `ledger.rejoined` row.
CREATE TABLE IF NOT EXISTS _amux_ledger_rejoined (
    rejoin_id TEXT NOT NULL,
    old_seq   INTEGER NOT NULL,
    event_id  TEXT NOT NULL,
    prev_hash TEXT NOT NULL,
    hash      TEXT NOT NULL,
    PRIMARY KEY (rejoin_id, old_seq)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_amux_ledger_rejoined_old_seq ON _amux_ledger_rejoined(old_seq);

CREATE TRIGGER IF NOT EXISTS amux_ledger_rejoined_no_update
BEFORE UPDATE ON _amux_ledger_rejoined
BEGIN SELECT RAISE(ABORT, 'rejoin records are append-only'); END;

CREATE TRIGGER IF NOT EXISTS amux_ledger_rejoined_no_delete
BEFORE DELETE ON _amux_ledger_rejoined
BEGIN SELECT RAISE(ABORT, 'rejoin records are append-only'); END;
