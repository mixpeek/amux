-- Page API calls: centralized log of every API request to a worker-backed page.
-- The page's own page.db carries the request/response for its worker; this table
-- is the fleet-wide record so the owner, the request log and the billing surface
-- can see every call without opening each page's file.
CREATE TABLE IF NOT EXISTS page_api_calls (
    id INTEGER PRIMARY KEY,
    page TEXT NOT NULL,
    method TEXT NOT NULL,
    path TEXT NOT NULL,
    status INTEGER,
    caller TEXT,
    api_key_id TEXT,
    worker TEXT,
    request_body TEXT,
    response_body TEXT,
    duration_ms INTEGER,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f','now')),
    responded_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_page_api_calls_page ON page_api_calls(page, created_at);
CREATE INDEX IF NOT EXISTS idx_page_api_calls_created ON page_api_calls(created_at);

-- Page API keys: each page can have API keys for external callers.
CREATE TABLE IF NOT EXISTS page_api_keys (
    id TEXT PRIMARY KEY,
    page TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    key_hash TEXT NOT NULL,
    created_by TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f','now')),
    revoked_at TEXT,
    last_used_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_page_api_keys_page ON page_api_keys(page);
CREATE INDEX IF NOT EXISTS idx_page_api_keys_hash ON page_api_keys(key_hash);
