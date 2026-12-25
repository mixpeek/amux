-- Lands onto an App's linked branch (api/app_land.rs, docs/design/apps-cicd.md).
ALTER TABLE app_repos ADD COLUMN release_on_land INTEGER NOT NULL DEFAULT 0;

CREATE TABLE IF NOT EXISTS app_lands (
    id           TEXT PRIMARY KEY,
    app          TEXT NOT NULL,
    repo         TEXT NOT NULL,
    branch       TEXT NOT NULL,
    checks       TEXT NOT NULL,              -- the link's command, as it was
    linked_by    TEXT NOT NULL,
    requested_by TEXT NOT NULL,              -- owner, or worker:<name>
    request      TEXT NOT NULL DEFAULT '',   -- MSG-<id>, comma separated: named, and from the commits
    base         TEXT NOT NULL DEFAULT '',   -- the branch's commit it was put on
    head         TEXT NOT NULL DEFAULT '',   -- the worker's commit
    sha          TEXT NOT NULL DEFAULT '',   -- the commit pushed; written before the push
    subject      TEXT NOT NULL DEFAULT '',
    commits      INTEGER NOT NULL DEFAULT 0,
    attempts     INTEGER NOT NULL DEFAULT 0, -- above 1: a race was lost and it was checked again
    state        TEXT NOT NULL DEFAULT 'active', -- active, landed, failed, interrupted, unknown
    stage        TEXT NOT NULL DEFAULT 'queued', -- queued, fetch, compose, checks, push
    stages       TEXT NOT NULL DEFAULT '[]',
    error        TEXT NOT NULL DEFAULT '',
    log          TEXT NOT NULL DEFAULT '',
    release_id   TEXT NOT NULL DEFAULT '',
    created_at   INTEGER NOT NULL,           -- unix seconds
    finished_at  INTEGER                     -- unix seconds
);
CREATE INDEX IF NOT EXISTS idx_app_lands_app ON app_lands(app, created_at);
