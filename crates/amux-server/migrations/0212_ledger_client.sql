-- Which device a command came from (api/attribution.rs). The actor says who the
-- server proved; `client` says where they were: JSON with the device ("Chrome on
-- Mac"), the browser's stable id, the address, and for a local request that named
-- nobody, the process that sent it. Hashed only when set (ledger.rs `fields`), so
-- rows sealed before this migration keep their hashes.
-- ADDCOL: _amux_ledger client TEXT

DROP TRIGGER IF EXISTS amux_ledger_no_update;
CREATE TRIGGER IF NOT EXISTS amux_ledger_no_update
BEFORE UPDATE OF seq, event_id, ts, kind, trace_id, parent_event_id,
    authority, policy_version, action, input_hash, output_hash,
    decision, outcome, cost_microusd, source_table, source_id,
    span_id, parent_span_id, trace_source ON _amux_ledger
BEGIN SELECT RAISE(ABORT, 'ledger is append-only'); END;

-- A device and an address are personal data: an erasure clears them, and
-- nothing else may touch them.
DROP TRIGGER IF EXISTS amux_ledger_client_erase_only;
CREATE TRIGGER IF NOT EXISTS amux_ledger_client_erase_only
BEFORE UPDATE OF client ON _amux_ledger
WHEN NEW.client IS NOT OLD.client
 AND (NEW.client IS NOT NULL
      OR NOT EXISTS (SELECT 1 FROM _amux_ledger_erase_gate g WHERE g.seq = OLD.seq))
BEGIN SELECT RAISE(ABORT, 'ledger is append-only'); END;

-- The first draft of a touch the owner edited, looked up per touch by the
-- Outbound feed.
CREATE INDEX IF NOT EXISTS idx_crm_voice_examples_touch ON crm_voice_examples(touch_id);
