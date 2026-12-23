-- One attributed record of every decision about something a worker proposed:
-- what was proposed, what was decided, by whom and how that was proven, the
-- final words, the reason, what the reviewer was shown, which model wrote it,
-- and whether its owner had agreed to training when it was made. It has two
-- readers: policy-rule suggestions and the training export (api/decision_record.rs).
-- The ledger proves a decision happened and stores hashes; this stores the content.
CREATE TABLE IF NOT EXISTS decision_records (
    id               TEXT PRIMARY KEY,
    kind             TEXT NOT NULL,              -- email | outbound | chat | social | grant | land | capability | publish | doc_edit
    item_id          TEXT NOT NULL,
    workflow         TEXT NOT NULL,              -- kind plus what it does: outbound/slack/post
    worker           TEXT NOT NULL DEFAULT '',   -- who proposed it
    action           TEXT NOT NULL,              -- approved | edited | rejected | withdrawn | expired
    actor            TEXT NOT NULL,
    authority        TEXT NOT NULL,              -- person | person_unproven | rule | worker | clock
    reason           TEXT NOT NULL DEFAULT '',
    proposal         TEXT NOT NULL DEFAULT '',   -- secrets masked
    final            TEXT NOT NULL DEFAULT '',   -- what went ahead; empty when nothing did
    content_captured INTEGER NOT NULL DEFAULT 0, -- 0: this kind's text could not be read, never "it was empty"
    context          TEXT NOT NULL DEFAULT '{}', -- what the decision was about: recipient, channel, amount
    review           TEXT NOT NULL DEFAULT '{}', -- what the reviewer was shown and for how long, as their screen reported it
    prior_reviews_1h INTEGER,                    -- decisions the same person made in the hour before: many means tired
    options          TEXT NOT NULL DEFAULT '[]', -- the choices offered
    standing_id      INTEGER,                    -- the rule that decided, when one did
    provider         TEXT NOT NULL DEFAULT '',
    model            TEXT NOT NULL DEFAULT '',
    conversation     TEXT NOT NULL DEFAULT '',   -- joins trace_archive: the full context the model saw
    task_attempt     TEXT NOT NULL DEFAULT '',   -- joins task_episodes: start state, environment, memory hash
    amux_build       TEXT NOT NULL DEFAULT '',
    trace_id         TEXT,
    span_id          TEXT,                       -- joins _amux_ledger
    consent          TEXT NOT NULL DEFAULT 'none', -- none | own | shared, as it stood when decided
    consent_source   TEXT NOT NULL DEFAULT '',
    content_sha      TEXT NOT NULL DEFAULT '',   -- the proposal's, for keeping copies out of both train and test
    proposed_at      REAL,
    decided_at       REAL NOT NULL,
    UNIQUE (kind, item_id, action, content_sha, final)
);
CREATE INDEX IF NOT EXISTS idx_decision_records_workflow ON decision_records (workflow, decided_at);
CREATE INDEX IF NOT EXISTS idx_decision_records_worker ON decision_records (worker, decided_at);
CREATE INDEX IF NOT EXISTS idx_decision_records_actor ON decision_records (actor, decided_at);

-- What happened afterwards. Many per decision, each with its own time.
CREATE TABLE IF NOT EXISTS decision_outcomes (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    kind        TEXT NOT NULL,
    item_id     TEXT NOT NULL,
    what        TEXT NOT NULL,                   -- sent | failed | replied | reverted | ...
    detail      TEXT NOT NULL DEFAULT '',
    at          REAL NOT NULL,
    UNIQUE (kind, item_id, what, detail)
);
CREATE INDEX IF NOT EXISTS idx_decision_outcomes_item ON decision_outcomes (kind, item_id);

-- Which decisions left in which export, so a deletion can name every copy.
CREATE TABLE IF NOT EXISTS decision_exports (
    id      TEXT PRIMARY KEY,
    at      REAL NOT NULL,
    by      TEXT NOT NULL,
    request TEXT NOT NULL,
    file    TEXT NOT NULL,
    sha256  TEXT NOT NULL,
    rows    INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS decision_export_items (
    export_id   TEXT NOT NULL,
    decision_id TEXT NOT NULL,
    PRIMARY KEY (export_id, decision_id)
);
CREATE INDEX IF NOT EXISTS idx_decision_export_items_decision ON decision_export_items (decision_id);

-- Written by the store, so no code path that finishes a send can forget it.
CREATE TRIGGER IF NOT EXISTS decision_outcome_from_outbound
AFTER UPDATE OF state ON outbound_requests
WHEN NEW.state <> OLD.state AND NEW.state IN ('sent', 'failed', 'cancelled')
BEGIN
    INSERT OR IGNORE INTO decision_outcomes (kind, item_id, what, detail, at)
    VALUES ('outbound', 'OUT-' || NEW.id, NEW.state, COALESCE(NEW.result_url, ''), CAST(strftime('%s','now') AS REAL));
END;
CREATE TRIGGER IF NOT EXISTS decision_outcome_from_social
AFTER UPDATE OF status ON social_queue
WHEN NEW.status <> OLD.status AND NEW.status IN ('posted', 'failed', 'cancelled')
BEGIN
    INSERT OR IGNORE INTO decision_outcomes (kind, item_id, what, detail, at)
    VALUES ('social', CAST(NEW.id AS TEXT), NEW.status, COALESCE(NEW.url, ''), CAST(strftime('%s','now') AS REAL));
END;
