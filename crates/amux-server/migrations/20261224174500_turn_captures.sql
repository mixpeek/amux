-- One row per turn of a worker: the state it started from, so the turn can be
-- run again later (api/turn_capture.rs, docs/design/turn-capture.md). File
-- contents live in ~/.amux/replay, keyed by `world`; the conversation stays in
-- the provider's transcript and the trace archive, keyed by `conversation`.
CREATE TABLE IF NOT EXISTS turn_captures (
    id            TEXT PRIMARY KEY,
    worker        TEXT NOT NULL,
    provider      TEXT NOT NULL DEFAULT '',
    model         TEXT NOT NULL DEFAULT '',
    conversation  TEXT NOT NULL DEFAULT '',   -- the provider's id; joins trace_archive.conv_id
    mid_turn      INTEGER NOT NULL DEFAULT 0, -- 1: the message arrived while a turn was already running
    started_at    REAL NOT NULL,              -- when the provider reported the turn
    ended_at      REAL,
    end_reason    TEXT NOT NULL DEFAULT '',   -- stop | next_message | session
    work_dir      TEXT NOT NULL DEFAULT '',
    repo_root     TEXT NOT NULL DEFAULT '',
    world_state   TEXT NOT NULL DEFAULT 'pending', -- pending | captured | reused | not_git | late | store_full | disk_low | failed
    world         TEXT NOT NULL DEFAULT '',   -- manifest hash in ~/.amux/replay
    world_at      REAL,                       -- when those files were read; compare with started_at
    left_out      INTEGER NOT NULL DEFAULT 0, -- files named in the manifest whose contents were not kept
    shared_with   INTEGER NOT NULL DEFAULT 0, -- other workers mid-turn in the same checkout
    end_world     TEXT NOT NULL DEFAULT '',
    end_world_at  REAL,
    bytes_added   INTEGER NOT NULL DEFAULT 0, -- new bytes this row put in the store
    config        TEXT NOT NULL DEFAULT '{}', -- hashes of the settings layers and memory, amux build, time zone
    note          TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_turn_captures_worker ON turn_captures (worker, started_at);
CREATE INDEX IF NOT EXISTS idx_turn_captures_started ON turn_captures (started_at);
CREATE INDEX IF NOT EXISTS idx_turn_captures_open ON turn_captures (worker) WHERE ended_at IS NULL;
