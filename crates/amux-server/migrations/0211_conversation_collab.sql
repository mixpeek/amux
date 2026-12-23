-- Messages, the rest of the team chat (owner, 2026-12-23, MSG-164268: "it
-- should be like Slack, an amux version of Slack ... multiplayer, coordination,
-- and threads with workers"). api/conversations/collab.rs. Times are epoch
-- milliseconds. `reader` and `key` are person:<email|owner> or worker:<name>.

-- A reply also shown in the conversation itself ("also send to #channel").
-- ADDCOL: conversation_posts broadcast INTEGER NOT NULL DEFAULT 0
-- What a channel is about, shown in its header.
-- ADDCOL: group_config channel_topic TEXT NOT NULL DEFAULT ''
-- ADDCOL: group_config channel_purpose TEXT NOT NULL DEFAULT ''

-- One reader's settings for one conversation.
CREATE TABLE IF NOT EXISTS conversation_prefs (
    reader     TEXT NOT NULL,
    conv       TEXT NOT NULL,
    starred    INTEGER NOT NULL DEFAULT 0,
    muted      INTEGER NOT NULL DEFAULT 0,
    hidden     INTEGER NOT NULL DEFAULT 0,      -- left: out of the sidebar until rejoined
    notify     TEXT NOT NULL DEFAULT '',        -- '' (addressed to me) | all | mentions | none
    section    TEXT NOT NULL DEFAULT '',        -- the reader's own sidebar section
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (reader, conv)
);

-- Later: a post saved, or a note with an optional reminder (remind_at). A
-- post's reminder is its conversation_reminders row.
CREATE TABLE IF NOT EXISTS conversation_saved (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    reader      TEXT NOT NULL,
    post_id     INTEGER,
    note        TEXT NOT NULL DEFAULT '',
    state       TEXT NOT NULL DEFAULT 'open',   -- open | done
    remind_at   INTEGER,
    reminded_at INTEGER,
    created_at  INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_conversation_saved_post ON conversation_saved (reader, post_id) WHERE post_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_conversation_saved_due ON conversation_saved (remind_at) WHERE remind_at IS NOT NULL AND reminded_at IS NULL;

-- Words typed and not sent, kept per conversation or thread, on every device.
CREATE TABLE IF NOT EXISTS conversation_drafts (
    reader     TEXT NOT NULL,
    conv       TEXT NOT NULL,
    root       INTEGER NOT NULL DEFAULT 0,      -- 0: the conversation's own box
    body       TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (reader, conv, root)
);

-- A post to make later. It becomes `sent` in the same transaction as the post,
-- so a restart neither loses nor repeats it.
CREATE TABLE IF NOT EXISTS conversation_scheduled (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    author_key TEXT NOT NULL,
    gateway    INTEGER NOT NULL DEFAULT 0,      -- identity came from the cloud gateway
    conv       TEXT NOT NULL,
    parent_id  INTEGER,
    broadcast  INTEGER NOT NULL DEFAULT 0,
    body       TEXT NOT NULL,
    send_at    INTEGER NOT NULL,
    state      TEXT NOT NULL DEFAULT 'pending', -- pending | sent | failed | cancelled
    error      TEXT NOT NULL DEFAULT '',
    post_id    INTEGER,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_conversation_scheduled_due ON conversation_scheduled (state, send_at);

-- Following a thread, or not, against the default (you follow what you wrote
-- in or were mentioned in).
CREATE TABLE IF NOT EXISTS conversation_follows (
    reader    TEXT NOT NULL,
    root      INTEGER NOT NULL,
    following INTEGER NOT NULL,
    PRIMARY KEY (reader, root)
);

-- A person's status and do-not-disturb.
CREATE TABLE IF NOT EXISTS conversation_status (
    key        TEXT PRIMARY KEY,
    emoji      TEXT NOT NULL DEFAULT '',
    text       TEXT NOT NULL DEFAULT '',
    until      INTEGER,
    dnd_until  INTEGER,
    updated_at INTEGER NOT NULL
);

-- @handle for several people and workers at once.
CREATE TABLE IF NOT EXISTS conversation_usergroups (
    handle     TEXT PRIMARY KEY,
    title      TEXT NOT NULL DEFAULT '',
    members    TEXT NOT NULL DEFAULT '[]',      -- ["person:<email>", "worker:<name>", ...]
    created_by TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

-- When each reaction was made, for Activity (the post keeps only who).
CREATE TABLE IF NOT EXISTS conversation_reaction_log (
    post_id INTEGER NOT NULL,
    emoji   TEXT NOT NULL,
    by_key  TEXT NOT NULL,
    ts      INTEGER NOT NULL,
    PRIMARY KEY (post_id, emoji, by_key)
);

-- Everything before today is read: Threads and Activity start empty instead of
-- opening with every old reply as new.
INSERT OR IGNORE INTO conversation_reads (reader, conv, last_id)
    SELECT '*', 't:baseline', COALESCE(MAX(id), 0) FROM conversation_posts;
INSERT OR IGNORE INTO conversation_reads (reader, conv, last_id)
    VALUES ('*', 'a:baseline', CAST(strftime('%s', 'now') AS INTEGER) * 1000);

-- A post with a reminder waiting is in Later, as one set from now on is.
INSERT OR IGNORE INTO conversation_saved (reader, post_id, created_at)
    SELECT reader, post_id, created_at FROM conversation_reminders WHERE fired_at IS NULL;
