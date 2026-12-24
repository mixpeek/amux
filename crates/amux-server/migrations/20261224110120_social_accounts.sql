-- Social accounts the owner adds in the Social tab (api/social_accounts.rs),
-- beside the ones server.env already names. A row maps an amux account name to
-- the handle it must be signed in as and the browser profile, LinkedIn page or
-- connector it posts through.
CREATE TABLE social_accounts (
    platform TEXT NOT NULL,
    account TEXT NOT NULL,
    handle TEXT NOT NULL DEFAULT '',
    profile TEXT NOT NULL DEFAULT '',
    connector TEXT NOT NULL DEFAULT '',
    page TEXT NOT NULL DEFAULT '',
    added_by TEXT NOT NULL DEFAULT '',
    added_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (platform, account)
);

-- The latest sign-in check of each account, whichever source it is from.
-- signed_in is 1 or 0 when measured and NULL when the check could not tell.
CREATE TABLE social_account_checks (
    platform TEXT NOT NULL,
    account TEXT NOT NULL,
    checked_at INTEGER NOT NULL,
    signed_in INTEGER,
    seen TEXT NOT NULL DEFAULT '',
    detail TEXT NOT NULL DEFAULT '',
    source TEXT NOT NULL DEFAULT 'check',
    PRIMARY KEY (platform, account)
);

-- Every owner reassignment of a queued post's responsible worker.
CREATE TABLE social_queue_assignments (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    queue_id INTEGER NOT NULL REFERENCES social_queue(id),
    from_session TEXT NOT NULL,
    to_session TEXT NOT NULL,
    by TEXT NOT NULL,
    reason TEXT NOT NULL DEFAULT '',
    at INTEGER NOT NULL
);
CREATE INDEX social_queue_assignments_queue ON social_queue_assignments (queue_id);

-- When the responsible worker was told a post failed, and what happened.
ALTER TABLE social_queue ADD COLUMN notified_at INTEGER;
ALTER TABLE social_queue ADD COLUMN notify_note TEXT;
-- Failures from before failure messages existed are not messaged now.
UPDATE social_queue SET notified_at = 0, notify_note = 'failed before failure messages existed'
 WHERE status IN ('failed', 'uncertain');
