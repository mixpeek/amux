-- Links to our own sites that went out in a sequence, a message or a social post
-- (api/analytics/links.rs). The page's address carries `amx=<token>`; this says what
-- the token means, so a visit is joined to the touch, person or post that caused it.
-- Written in the transaction that writes the touch or post. One row per link sent:
-- at 100x today's volume that is a few million small rows, always read by token or ref.
CREATE TABLE IF NOT EXISTS tracked_links (
    token    TEXT PRIMARY KEY,
    url      TEXT NOT NULL,
    kind     TEXT NOT NULL,               -- touch | post | link
    ref      TEXT NOT NULL DEFAULT '',    -- TCH-9, a social group id, or empty
    contact  TEXT NOT NULL DEFAULT '',
    source   TEXT NOT NULL DEFAULT '',
    medium   TEXT NOT NULL DEFAULT '',
    campaign TEXT NOT NULL DEFAULT '',
    content  TEXT NOT NULL DEFAULT '',
    term     TEXT NOT NULL DEFAULT '',
    made_by  TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL         -- epoch seconds
);
CREATE INDEX IF NOT EXISTS idx_tracked_links_ref ON tracked_links(kind, ref);
CREATE INDEX IF NOT EXISTS idx_tracked_links_campaign ON tracked_links(campaign, created_at);
