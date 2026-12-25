-- Who reviewed which exact version of a change, and what they said
-- (api/reviews.rs, docs/design/reviews.md). Times are epoch seconds.

-- One change: the versions its author has shown, of which one is the latest.
CREATE TABLE IF NOT EXISTS review_changes (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    repo            TEXT NOT NULL,
    subject         TEXT NOT NULL,
    subject_key     TEXT NOT NULL,               -- lower case, for joining a new version
    author          TEXT NOT NULL DEFAULT '',
    latest_patch_id TEXT NOT NULL DEFAULT '',
    created_at      REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_review_changes_key ON review_changes (repo, author, subject_key, id);

-- One version: a commit's `git patch-id --stable`. A rebase keeps the row.
CREATE TABLE IF NOT EXISTS review_versions (
    repo       TEXT NOT NULL,
    patch_id   TEXT NOT NULL,
    change_id  INTEGER NOT NULL,
    exact_id   TEXT NOT NULL DEFAULT '',         -- `git patch-id --verbatim`: patch_id ignores whitespace, this does not. Empty when claimed
    commit_sha TEXT NOT NULL,                    -- where it was last seen
    subject    TEXT NOT NULL DEFAULT '',
    authors    TEXT NOT NULL DEFAULT '[]',       -- everyone who may not review it: [{kind,name}]
    proof      TEXT NOT NULL CHECK (proof IN ('git', 'claimed')),
    version_at REAL NOT NULL,                    -- the commit's time; the newest is the latest
    PRIMARY KEY (repo, patch_id)
);
CREATE INDEX IF NOT EXISTS idx_review_versions_change ON review_versions (change_id, version_at);
CREATE INDEX IF NOT EXISTS idx_review_versions_commit ON review_versions (commit_sha);
CREATE INDEX IF NOT EXISTS idx_review_versions_patch ON review_versions (patch_id);

-- One reviewer's review of one version.
CREATE TABLE IF NOT EXISTS reviews (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    change_id         INTEGER NOT NULL,
    repo              TEXT NOT NULL,
    patch_id          TEXT NOT NULL,
    exact_id          TEXT NOT NULL DEFAULT '',
    commit_sha        TEXT NOT NULL,             -- the commit the reviewer was shown
    author_kind       TEXT NOT NULL DEFAULT '',
    author            TEXT NOT NULL DEFAULT '',
    requester_kind    TEXT NOT NULL DEFAULT '',  -- empty: nobody asked
    requester         TEXT NOT NULL DEFAULT '',
    -- account: a login on another site. Whoever holds the login made it, which proves no person.
    reviewer_kind     TEXT NOT NULL CHECK (reviewer_kind IN ('worker', 'person', 'automatic', 'account')),
    reviewer          TEXT NOT NULL CHECK (reviewer <> ''),
    verdict           TEXT NOT NULL CHECK (verdict IN ('requested', 'approved', 'changes_requested', 'declined', 'withdrawn')),
    current           INTEGER NOT NULL DEFAULT 1, -- its version is the change's latest
    why               TEXT NOT NULL DEFAULT '',
    reason            TEXT NOT NULL DEFAULT '',
    findings          INTEGER,
    proof             TEXT NOT NULL DEFAULT '',  -- how the decider was known
    source_kind       TEXT NOT NULL DEFAULT '',
    source_id         TEXT NOT NULL DEFAULT '',
    delivery          TEXT NOT NULL DEFAULT '',  -- pending | sent | queued | failed | listed
    delivery_note     TEXT NOT NULL DEFAULT '',
    requested_at      REAL NOT NULL,
    first_response_at REAL,
    decided_at        REAL
);
-- One review per version and reviewer, so a repeated request is the same review.
CREATE UNIQUE INDEX IF NOT EXISTS idx_reviews_one ON reviews (repo, patch_id, exact_id, reviewer_kind, reviewer) WHERE verdict <> 'withdrawn';
CREATE INDEX IF NOT EXISTS idx_reviews_patch ON reviews (patch_id);
CREATE INDEX IF NOT EXISTS idx_reviews_change ON reviews (change_id);
CREATE INDEX IF NOT EXISTS idx_reviews_time ON reviews (requested_at, id);
CREATE INDEX IF NOT EXISTS idx_reviews_state ON reviews (verdict, current, requested_at, id);
CREATE INDEX IF NOT EXISTS idx_reviews_reviewer ON reviews (reviewer, requested_at, id);
CREATE INDEX IF NOT EXISTS idx_reviews_requester ON reviews (requester, requested_at, id);
CREATE INDEX IF NOT EXISTS idx_reviews_author ON reviews (author, requested_at, id);
CREATE INDEX IF NOT EXISTS idx_reviews_repo ON reviews (repo, requested_at, id);

-- Every step of every review. Added to, never changed.
CREATE TABLE IF NOT EXISTS review_events (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    review_id  INTEGER NOT NULL,
    step       TEXT NOT NULL,   -- a verdict, or delivered | delivery_failed | out_of_date | current_again
    actor_kind TEXT NOT NULL,
    actor      TEXT NOT NULL,
    proof      TEXT NOT NULL,
    patch_id   TEXT NOT NULL,
    note       TEXT NOT NULL DEFAULT '',
    at         REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_review_events_review ON review_events (review_id, id);
CREATE TRIGGER IF NOT EXISTS review_events_no_update BEFORE UPDATE ON review_events
BEGIN SELECT RAISE(ABORT, 'review history is added to, never changed'); END;
CREATE TRIGGER IF NOT EXISTS review_events_no_delete BEFORE DELETE ON review_events
BEGIN SELECT RAISE(ABORT, 'review history is added to, never changed'); END;
-- What was reviewed never changes: a new version is a new review.
CREATE TRIGGER IF NOT EXISTS reviews_version_fixed BEFORE UPDATE OF repo, patch_id, exact_id, commit_sha, reviewer_kind ON reviews
WHEN NEW.repo <> OLD.repo OR NEW.patch_id <> OLD.patch_id OR NEW.exact_id <> OLD.exact_id OR NEW.commit_sha <> OLD.commit_sha OR NEW.reviewer_kind <> OLD.reviewer_kind
BEGIN SELECT RAISE(ABORT, 'a review stays with the version it was made of'); END;

-- How far each automatic review source has been read.
CREATE TABLE IF NOT EXISTS review_imports (
    source  TEXT PRIMARY KEY,
    cursor  TEXT NOT NULL DEFAULT '',
    read_at REAL NOT NULL,
    n       INTEGER NOT NULL DEFAULT 0,
    note    TEXT NOT NULL DEFAULT ''
);
