-- One row per device signed in as the owner (GitHub #558). Every device used to
-- hold the same cookie, derived from the owner token, so one lost phone could
-- be signed out only by rotating the token everywhere.
--   secret_hash: sha256 over the owner token and the cookie's random secret, so
--                rotating the token ends every session. The secret is not stored.
--   via:         bearer, tailnet, cloudflare_access, desktop_handoff, upgrade.
CREATE TABLE owner_sessions (
  id TEXT PRIMARY KEY,
  secret_hash TEXT NOT NULL UNIQUE,
  created_at REAL NOT NULL,
  last_seen REAL NOT NULL,
  expires_at REAL NOT NULL,
  revoked_at REAL,
  via TEXT NOT NULL,
  user_agent TEXT NOT NULL DEFAULT ''
);
-- The old shared cookie. It lived 30 days in a browser, so it is honoured that
-- long after this migration and swapped for a session on the next page load.
INSERT INTO owner_sessions (id, secret_hash, created_at, last_seen, expires_at, via)
VALUES ('shared', 'shared', unixepoch(), unixepoch(), unixepoch() + 2592000, 'shared');
