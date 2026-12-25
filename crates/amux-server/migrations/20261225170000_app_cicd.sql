-- An App's git repository and its releases (api/app_cicd.rs, docs/design/apps-cicd.md).
CREATE TABLE IF NOT EXISTS app_repos (
    app        TEXT PRIMARY KEY,
    repo       TEXT NOT NULL,
    branch     TEXT NOT NULL,
    checks     TEXT NOT NULL,              -- must exit 0 before anything is released
    build      TEXT NOT NULL DEFAULT '',
    artifact   TEXT NOT NULL DEFAULT 'index.html',
    health     TEXT NOT NULL DEFAULT '',
    linked_by  TEXT NOT NULL,              -- owner, or worker:<name>
    linked_at  INTEGER NOT NULL            -- unix seconds
);

-- The workers the owner allowed to link and release an App.
CREATE TABLE IF NOT EXISTS app_release_workers (
    app        TEXT NOT NULL,
    session    TEXT NOT NULL,              -- the worker; a rename carries it
    allowed_by TEXT NOT NULL,
    allowed_at INTEGER NOT NULL,           -- unix seconds
    PRIMARY KEY (app, session)
);

-- One row per release. It keeps the link as it was, so a later edit of the
-- link does not rewrite what an earlier release ran.
CREATE TABLE IF NOT EXISTS app_releases (
    id              TEXT PRIMARY KEY,
    app             TEXT NOT NULL,
    repo            TEXT NOT NULL,
    branch          TEXT NOT NULL,
    sha             TEXT NOT NULL DEFAULT '',
    subject         TEXT NOT NULL DEFAULT '',
    checks          TEXT NOT NULL,
    build           TEXT NOT NULL DEFAULT '',
    artifact        TEXT NOT NULL,
    health          TEXT NOT NULL DEFAULT '',
    linked_by       TEXT NOT NULL,
    requested_by    TEXT NOT NULL,
    request         TEXT NOT NULL DEFAULT '',   -- MSG-<id> it serves
    state           TEXT NOT NULL DEFAULT 'active', -- active, live, failed, rolled_back, interrupted, edited
    stage           TEXT NOT NULL DEFAULT 'queued', -- queued, fetch, checks, build, switch, health
    stages          TEXT NOT NULL DEFAULT '[]',
    artifact_sha256 TEXT NOT NULL DEFAULT '',
    previous_sha256 TEXT NOT NULL DEFAULT '',
    error           TEXT NOT NULL DEFAULT '',
    log             TEXT NOT NULL DEFAULT '',
    created_at      INTEGER NOT NULL,      -- unix seconds
    finished_at     INTEGER                -- unix seconds
);
CREATE INDEX IF NOT EXISTS idx_app_releases_app ON app_releases(app, created_at);
CREATE UNIQUE INDEX IF NOT EXISTS idx_app_releases_one_active ON app_releases(app) WHERE finished_at IS NULL;
