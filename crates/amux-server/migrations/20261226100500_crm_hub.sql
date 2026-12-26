-- The CRM collects people by itself (api/crm_hub.rs, docs/design/crm-attio-apollo.md).
-- Where each person was seen: one row per person and place, kept up to date.
CREATE TABLE IF NOT EXISTS crm_identities (
    contact_id TEXT NOT NULL,
    source     TEXT NOT NULL,              -- mail, calendar, bookings, signatures, app:<name>, posthog, or a caller's own
    key        TEXT NOT NULL,              -- their id there
    first_seen INTEGER NOT NULL,
    last_seen  INTEGER NOT NULL,
    props      TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY (contact_id, source, key)
);
CREATE INDEX IF NOT EXISTS idx_crm_identities_source ON crm_identities(source, last_seen);

-- Addresses in the connected mailboxes, before anyone is made of them: a person
-- is someone we wrote to who also wrote to us.
CREATE TABLE IF NOT EXISTS crm_correspondents (
    address  TEXT PRIMARY KEY,
    account  TEXT NOT NULL,                -- the mailbox to read their history from
    name     TEXT NOT NULL DEFAULT '',
    wrote_at INTEGER,                      -- we wrote to them
    heard_at INTEGER,                      -- they wrote to us
    settled  INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_crm_correspondents_due ON crm_correspondents(settled) WHERE wrote_at IS NOT NULL AND heard_at IS NOT NULL;
