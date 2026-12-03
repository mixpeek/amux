-- Post-quantum signatures on ledger checkpoints (api/ledger_checkpoint.rs).
-- A v2 checkpoint is signed twice over one message that names both keys:
-- Ed25519, as before, and ML-DSA-65, which a quantum computer cannot forge.
-- v1 rows keep both columns empty and verify as they always did.
ALTER TABLE _amux_ledger_checkpoints ADD COLUMN pq_public_key TEXT NOT NULL DEFAULT '';
ALTER TABLE _amux_ledger_checkpoints ADD COLUMN pq_signature TEXT NOT NULL DEFAULT '';
