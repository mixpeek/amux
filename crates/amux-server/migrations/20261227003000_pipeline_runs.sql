-- A piece of work as stages (api/pipeline_runs.rs, amux-core pipeline.rs, VISION.md A25). The plan is kept
-- whole with every version it had; where the work stands is worked out from pipeline_run_events and never
-- stored as truth. Growth: one row a piece of work and a few events a stage. Machine heartbeats update one row
-- (pipeline_run_beats) and are never appended.
CREATE TABLE IF NOT EXISTS pipeline_runs (
    id         TEXT PRIMARY KEY,
    worker     TEXT NOT NULL,
    kind       TEXT NOT NULL DEFAULT '',   -- the template it came from; 'code', 'site' and 'auto' (a commit began it) are also followed in git
    request    TEXT NOT NULL DEFAULT '',   -- MSG-<n>
    plan       TEXT NOT NULL,              -- JSON, the version in force
    version    INTEGER NOT NULL DEFAULT 1,
    dir        TEXT NOT NULL DEFAULT '',   -- the checkout a commit was made in, when a commit began it
    began      INTEGER NOT NULL,
    closed     INTEGER,
    closed_why TEXT NOT NULL DEFAULT ''    -- done, or the reason it was stopped
);
CREATE INDEX IF NOT EXISTS idx_pipeline_runs_open ON pipeline_runs(closed, worker);
CREATE INDEX IF NOT EXISTS idx_pipeline_runs_worker ON pipeline_runs(worker, began);
CREATE TABLE IF NOT EXISTS pipeline_run_plans (
    run TEXT NOT NULL, version INTEGER NOT NULL, plan TEXT NOT NULL, by TEXT NOT NULL, why TEXT NOT NULL DEFAULT '', at INTEGER NOT NULL,
    PRIMARY KEY (run, version)
);
CREATE TABLE IF NOT EXISTS pipeline_run_events (
    seq   INTEGER PRIMARY KEY AUTOINCREMENT,
    run   TEXT NOT NULL,
    id    TEXT NOT NULL,                   -- the same id twice is the same event
    event TEXT NOT NULL,                   -- JSON, amux_core::pipeline::Event
    seen  INTEGER NOT NULL,                -- when amux heard; the event holds when it happened
    UNIQUE (run, id)
);
CREATE TABLE IF NOT EXISTS pipeline_run_beats (
    run TEXT NOT NULL, stage TEXT NOT NULL, event TEXT NOT NULL, PRIMARY KEY (run, stage)
);
