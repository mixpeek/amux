-- Bluetooth sensor readings (the Bluetooth tab, owner 2026-12-15).
--
-- A heart-rate strap or any other standard BLE sensor connects to the amux
-- iPhone app or to the dashboard in Chrome; whichever client holds the
-- connection uploads its readings here in batches. Append-only and idempotent
-- by the client-generated id, like location_points. Sessions (one workout)
-- are computed on read from the gaps between readings, so nothing here has to
-- be rewritten when that rule changes. All timestamps are epoch SECONDS.
CREATE TABLE IF NOT EXISTS bluetooth_samples (
    id          TEXT PRIMARY KEY,
    -- The sensor, as the recording client identifies it (Core Bluetooth or
    -- Web Bluetooth peripheral id; the two differ for one strap).
    device      TEXT NOT NULL,
    device_name TEXT NOT NULL DEFAULT '',
    -- Which client recorded it: "chrome", "iphone-1a2b3c4d", ...
    source      TEXT NOT NULL DEFAULT '',
    -- "heart_rate" (bpm) or "battery" (percent).
    kind        TEXT NOT NULL,
    ts          REAL NOT NULL,
    value       REAL NOT NULL,
    -- heart_rate only: RR intervals in milliseconds, as a JSON array.
    rr          TEXT,
    received    REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS bluetooth_samples_ts ON bluetooth_samples(ts);
CREATE INDEX IF NOT EXISTS bluetooth_samples_device_ts ON bluetooth_samples(device, ts);
