-- Artifacts, who may use them, and short-lived tokens (api/access.rs,
-- docs/design/table-artifacts.md). An id is permanent and never used again; an
-- alias is what people type, and can change. Times are unix seconds.
CREATE TABLE IF NOT EXISTS _amux_artifacts (
    id          TEXT PRIMARY KEY,
    kind        TEXT NOT NULL,
    alias       TEXT NOT NULL,
    location    TEXT NOT NULL,
    created_by  TEXT NOT NULL,
    created_for TEXT,
    trace       TEXT,
    parent      TEXT,
    created_at  INTEGER NOT NULL,
    deleted_at  INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS _amux_artifacts_alias ON _amux_artifacts (alias) WHERE deleted_at IS NULL;
CREATE TABLE IF NOT EXISTS _amux_artifact_grants (
    id         TEXT PRIMARY KEY,
    artifact   TEXT NOT NULL,
    principal  TEXT NOT NULL,
    body       TEXT NOT NULL,
    reason     TEXT NOT NULL DEFAULT '',
    granted_by TEXT NOT NULL,
    parent     TEXT,
    created_at INTEGER NOT NULL,
    revoked_at INTEGER,
    revoked_by TEXT
);
CREATE INDEX IF NOT EXISTS _amux_artifact_grants_of ON _amux_artifact_grants (artifact, revoked_at);
CREATE INDEX IF NOT EXISTS _amux_artifact_grants_to ON _amux_artifact_grants (principal, revoked_at);
CREATE TABLE IF NOT EXISTS _amux_access_tokens (
    hash       TEXT PRIMARY KEY,
    caller     TEXT NOT NULL,
    limits     TEXT NOT NULL,
    parent     TEXT,
    until      INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS _amux_access_tokens_end ON _amux_access_tokens (until);
