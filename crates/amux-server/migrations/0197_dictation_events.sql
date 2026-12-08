-- Every dictation take's story, from the device that recorded it
-- (api/dictation_events.rs). Dictation history keeps only takes that produced
-- text, and client beacons lived in a 500-entry in-memory ring and a log that
-- rolls over in about two hours, so a take that failed, heard silence, or lost
-- its microphone left nothing to read the next day (owner, 2026-12-08: "the mic
-- is unreliable in amux dictation ... make sure that sort of shit gets
-- logged"). Rows older than 30 days are removed as new ones arrive.
CREATE TABLE IF NOT EXISTS dictation_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts INTEGER NOT NULL,
    verdict TEXT NOT NULL,
    take TEXT NOT NULL DEFAULT '',
    client TEXT NOT NULL DEFAULT '',
    ua TEXT NOT NULL DEFAULT '',
    body TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS dictation_events_ts ON dictation_events (ts);
CREATE INDEX IF NOT EXISTS dictation_events_take ON dictation_events (take);
