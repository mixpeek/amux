-- Apple Health data from the amux iPhone app (AMUX-8650, docs/design/health-data.md).
--
-- The app reads HealthKit (read-only) and uploads every sample to the owner's
-- own server, the way location history uploads. One row per HealthKit sample,
-- keyed by HealthKit's own UUID, so a retried upload is a no-op. All
-- timestamps are epoch SECONDS.
--   kind: quantity (steps, heart rate, energy...), category (sleep, mindful
--         minutes...) or workout.
--   value/unit: the quantity in its canonical unit, the category's raw value,
--         or a workout's duration in seconds.
--   metadata: the sample's metadata and, for a workout, its activity type,
--         energy and distance, as JSON.
CREATE TABLE IF NOT EXISTS health_samples (
    id            TEXT PRIMARY KEY,
    device        TEXT NOT NULL DEFAULT '',
    kind          TEXT NOT NULL,
    type          TEXT NOT NULL,
    start         REAL NOT NULL,
    end           REAL NOT NULL,
    value         REAL,
    unit          TEXT,
    source        TEXT,
    source_bundle TEXT,
    device_name   TEXT,
    metadata      TEXT,
    received      REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS health_samples_type_start ON health_samples(type, start);
CREATE INDEX IF NOT EXISTS health_samples_start ON health_samples(start);

-- Samples deleted in Health on the phone: removed from health_samples and
-- remembered, so a late upload of the same sample does not bring it back.
CREATE TABLE IF NOT EXISTS health_deleted (
    id      TEXT PRIMARY KEY,
    device  TEXT NOT NULL DEFAULT '',
    deleted REAL NOT NULL
);
