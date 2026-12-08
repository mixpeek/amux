-- Account-level social analytics (MSG-121175 phase 4, api/social_account.rs):
-- one snapshot per account per day. A failed read is a row with measured = 0
-- and its error, so a missing figure is never read as zero.
CREATE TABLE IF NOT EXISTS social_account_metrics (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    platform  TEXT NOT NULL,
    account   TEXT NOT NULL,
    taken_at  INTEGER NOT NULL,
    source    TEXT NOT NULL DEFAULT '',   -- api | browser
    measured  INTEGER NOT NULL DEFAULT 0,
    metrics   TEXT NOT NULL DEFAULT '{}',
    error     TEXT
);
CREATE INDEX IF NOT EXISTS idx_social_account_metrics_acct
    ON social_account_metrics(platform, account, taken_at);
