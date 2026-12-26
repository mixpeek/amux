-- The CRM's own data model after Attio (typed attributes with history, lists,
-- saved views: api/crm_model.rs) and Apollo's sequence rules (A/B variants, a
-- pause per person, rules per sequence: api/crm_seq_rules.rs). Design and what
-- was learned from each: docs/design/crm-attio-apollo.md. Additive only.
CREATE TABLE IF NOT EXISTS crm_attributes (
    id          TEXT PRIMARY KEY,
    target      TEXT NOT NULL,                 -- person, company, deal, or a list's id
    slug        TEXT NOT NULL,
    title       TEXT NOT NULL,
    type        TEXT NOT NULL,
    multi       INTEGER NOT NULL DEFAULT 0,
    options     TEXT NOT NULL DEFAULT '[]',    -- [{title, target_days?}] for select and status
    description TEXT NOT NULL DEFAULT '',
    ai_prompt   TEXT NOT NULL DEFAULT '',      -- how a worker works the value out; empty: people fill it
    position    INTEGER NOT NULL DEFAULT 0,
    source      TEXT NOT NULL DEFAULT '',
    created     INTEGER NOT NULL,
    updated     INTEGER NOT NULL,
    archived    INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_crm_attributes_slug ON crm_attributes(target, slug) WHERE archived IS NULL;

-- One row per value a record has had; the current one has no active_until.
CREATE TABLE IF NOT EXISTS crm_values (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    attribute_id TEXT NOT NULL,
    record_id    TEXT NOT NULL,
    value        TEXT NOT NULL,                -- JSON
    active_from  INTEGER NOT NULL,
    active_until INTEGER,
    by           TEXT NOT NULL DEFAULT ''
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_crm_values_now ON crm_values(attribute_id, record_id) WHERE active_until IS NULL;
CREATE INDEX IF NOT EXISTS idx_crm_values_record ON crm_values(record_id, attribute_id);

CREATE TABLE IF NOT EXISTS crm_lists (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    object      TEXT NOT NULL,                 -- person, company or deal
    description TEXT NOT NULL DEFAULT '',
    source      TEXT NOT NULL DEFAULT '',
    created     INTEGER NOT NULL,
    updated     INTEGER NOT NULL,
    deleted     INTEGER
);

-- A record in a list. The same record may be in it twice (two runs of a process).
CREATE TABLE IF NOT EXISTS crm_entries (
    id        TEXT PRIMARY KEY,
    list_id   TEXT NOT NULL,
    record_id TEXT NOT NULL,
    source    TEXT NOT NULL DEFAULT '',
    created   INTEGER NOT NULL,
    updated   INTEGER NOT NULL,
    deleted   INTEGER
);
CREATE INDEX IF NOT EXISTS idx_crm_entries_list ON crm_entries(list_id) WHERE deleted IS NULL;
CREATE INDEX IF NOT EXISTS idx_crm_entries_record ON crm_entries(record_id) WHERE deleted IS NULL;

CREATE TABLE IF NOT EXISTS crm_views (
    id       TEXT PRIMARY KEY,
    name     TEXT NOT NULL,
    target   TEXT NOT NULL,                    -- person, company, deal, or a list's id
    layout   TEXT NOT NULL DEFAULT 'table',    -- table or kanban
    query    TEXT NOT NULL DEFAULT '{}',       -- {filter, sorts, columns, group_by, calculations}
    source   TEXT NOT NULL DEFAULT '',
    created  INTEGER NOT NULL,
    updated  INTEGER NOT NULL,
    deleted  INTEGER
);

ALTER TABLE crm_sequences ADD COLUMN rules TEXT NOT NULL DEFAULT '';          -- '' is every rule at its default
ALTER TABLE crm_enrollments ADD COLUMN paused_until TEXT NOT NULL DEFAULT ''; -- YYYY-MM-DD; held until that day
ALTER TABLE crm_enrollments ADD COLUMN paused_why TEXT NOT NULL DEFAULT '';
ALTER TABLE crm_enrollments ADD COLUMN paused_by TEXT NOT NULL DEFAULT '';
ALTER TABLE crm_touches ADD COLUMN variant TEXT NOT NULL DEFAULT '';          -- which A/B text this touch was planned from
