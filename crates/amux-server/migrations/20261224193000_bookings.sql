-- Scheduling (api/bookings/, docs/design/scheduling.md): pages people book time
-- on. Bodies are JSON; times are unix seconds.
CREATE TABLE IF NOT EXISTS bk_types (
    id         TEXT PRIMARY KEY,
    slug       TEXT NOT NULL UNIQUE,
    position   INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER NOT NULL,
    body       TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS bk_schedules (
    id         TEXT PRIMARY KEY,
    updated_at INTEGER NOT NULL,
    body       TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS bk_bookings (
    id         TEXT PRIMARY KEY,
    type_id    TEXT NOT NULL,
    starts     INTEGER NOT NULL,
    ends       INTEGER NOT NULL,
    status     TEXT NOT NULL,             -- confirmed | canceled
    updated_at INTEGER NOT NULL,
    body       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_bk_bookings_time ON bk_bookings(status, starts, ends);
-- A link that can be booked once.
CREATE TABLE IF NOT EXISTS bk_links (
    id         TEXT PRIMARY KEY,
    type_id    TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    used_by    TEXT
);
CREATE TABLE IF NOT EXISTS bk_polls (
    id         TEXT PRIMARY KEY,
    updated_at INTEGER NOT NULL,
    body       TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS bk_votes (
    poll_id    TEXT NOT NULL,
    email      TEXT NOT NULL,
    body       TEXT NOT NULL,
    PRIMARY KEY (poll_id, email)
);
