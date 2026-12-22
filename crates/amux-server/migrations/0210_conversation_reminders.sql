-- Messages reminders (Doron, 2026-12-22: "mark messages unread and also set a
-- reminder that sends a push notification to return to that message"). One
-- per person per post; setting it again moves it. `fired_at` is set when the
-- reminder job claims it, `devices` is how many web-push devices it reached.
CREATE TABLE IF NOT EXISTS conversation_reminders (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    reader     TEXT NOT NULL,              -- person:<email|owner>
    conv       TEXT NOT NULL,
    post_id    INTEGER NOT NULL,
    due_at     INTEGER NOT NULL,           -- unix millis
    created_at INTEGER NOT NULL,
    fired_at   INTEGER,
    devices    INTEGER,
    UNIQUE (reader, post_id)
);
CREATE INDEX IF NOT EXISTS idx_conversation_reminders_due ON conversation_reminders(fired_at, due_at);

-- Whose device a web-push subscription is, so a reminder reaches only the
-- person who set it. NULL until the device's page next loads and re-registers
-- (app.js _pushReconcile); a NULL one counts as the owner's, as every push
-- before this column did.
-- ADDCOL: push_subscriptions person TEXT
