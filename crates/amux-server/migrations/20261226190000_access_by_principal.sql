-- One caller's grants on one artifact, without reading everybody else's (api/access.rs grants_for).
CREATE INDEX IF NOT EXISTS _amux_artifact_grants_for ON _amux_artifact_grants (artifact, principal) WHERE revoked_at IS NULL;
