-- Posting time slots per social account (api/social_slots.rs). `times` is a
-- JSON array of canonical weekly slots ("mon 09:00"), local to `tz` (an IANA
-- zone name; '' means the server's local zone). A post sent with
-- scheduled_at "next" goes into the account's next slot that no queued,
-- held or publishing social_queue row already sits in.
CREATE TABLE IF NOT EXISTS social_slots (
    platform TEXT NOT NULL,
    account TEXT NOT NULL DEFAULT '',
    times TEXT NOT NULL DEFAULT '[]',
    tz TEXT NOT NULL DEFAULT '',
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (platform, account)
);
