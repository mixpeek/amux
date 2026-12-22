-- Universal versioning, phase 3 (docs/design/universal-versioning.md): who
-- made each journaled change. Filled at insert from the interaction the write
-- ran under (_amux_interactions.actor); NULL when a write ran outside any
-- interaction (a background job), which is said, never guessed.
-- ADDCOL: _amux_state_events actor TEXT
CREATE INDEX IF NOT EXISTS idx_amux_state_events_asset ON _amux_state_events(entity_type, entity_id, id);
