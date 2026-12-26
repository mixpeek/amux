-- Worker definitions others use by name (api/definitions.rs, amux-core/src/definition.rs). The definition
-- itself is a row of _amux_artifacts with kind 'worker'; these hang off its id. Times are unix seconds.
CREATE TABLE IF NOT EXISTS _amux_definition_versions (
    definition   TEXT NOT NULL,
    n            INTEGER NOT NULL,
    instructions TEXT NOT NULL,
    reach        TEXT NOT NULL,
    state        TEXT NOT NULL,
    made_by      TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    moved_by     TEXT,
    moved_at     INTEGER,
    PRIMARY KEY (definition, n)
);
-- Who uses it, by which channel, and the reach a person agreed to for them.
CREATE TABLE IF NOT EXISTS _amux_definition_users (
    definition TEXT NOT NULL,
    name       TEXT NOT NULL,
    channel    TEXT NOT NULL,
    agreed     TEXT NOT NULL,
    agreed_by  TEXT NOT NULL,
    agreed_at  INTEGER NOT NULL,
    PRIMARY KEY (definition, name)
);
-- What it learned, the artifact that came from, and the grants it was read under.
CREATE TABLE IF NOT EXISTS _amux_definition_learned (
    id         TEXT PRIMARY KEY,
    definition TEXT NOT NULL,
    text       TEXT NOT NULL,
    source     TEXT NOT NULL,
    grants     TEXT NOT NULL,
    made_by    TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS _amux_definition_learned_of ON _amux_definition_learned (definition, created_at);
-- One row a run. Never what it was given or what it answered. A null count was not measured.
CREATE TABLE IF NOT EXISTS _amux_definition_runs (
    id         TEXT PRIMARY KEY,
    definition TEXT NOT NULL,
    version    INTEGER NOT NULL,
    who        TEXT NOT NULL,
    used_as    TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    ms         INTEGER,
    tokens_in  INTEGER,
    tokens_out INTEGER,
    cost_usd   REAL,
    outcome    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS _amux_definition_runs_of ON _amux_definition_runs (definition, started_at);
CREATE INDEX IF NOT EXISTS _amux_definition_runs_by ON _amux_definition_runs (started_at, who);
-- Keyed hashes of the 8-word runs in what a run was given, 8 bytes each, for a day.
CREATE TABLE IF NOT EXISTS _amux_definition_marks (
    run        TEXT PRIMARY KEY,
    definition TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    marks      BLOB NOT NULL
);
CREATE INDEX IF NOT EXISTS _amux_definition_marks_of ON _amux_definition_marks (definition, created_at);
CREATE INDEX IF NOT EXISTS _amux_definition_marks_end ON _amux_definition_marks (created_at);
