-- One record per person (api/people.rs, VISION.md A21). A person is who every
-- app here and every workspace elsewhere means; an app keeps only what is its
-- own about them (role, blocked). Times are unix seconds.
CREATE TABLE IF NOT EXISTS people (
    id         TEXT PRIMARY KEY,          -- opaque, never reused; emails change
    email      TEXT NOT NULL,             -- the address last proven, for display
    name       TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_people_email ON people(lower(email));
-- How a person proved who they are. The pair (issuer, subject) is the proof;
-- the same amux Cloud account carries the same pair to every workspace.
--   issuer: an OpenID Connect issuer URL, or 'amux:member' for a member whose
--           invite was made for their address (subject: the member's id).
CREATE TABLE IF NOT EXISTS person_identities (
    issuer     TEXT NOT NULL,
    subject    TEXT NOT NULL,
    person_id  TEXT NOT NULL REFERENCES people(id),
    email      TEXT NOT NULL,             -- as proven at the last sign-in
    created_at INTEGER NOT NULL,
    last_at    INTEGER NOT NULL,
    PRIMARY KEY (issuer, subject)
);
CREATE INDEX IF NOT EXISTS idx_person_identities_person ON person_identities(person_id);
-- The person a member session belongs to: set when single sign-on makes it, or
-- at the session's first use for one made before this.
ALTER TABLE org_invites ADD COLUMN person_id TEXT;
