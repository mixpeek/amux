-- Signatures (api/signatures/, docs/design/signatures.md): documents sent out to
-- be signed. Each body is JSON with a keyed checksum (mac) over it, so a row
-- changed outside this code is refused instead of believed. PDFs are files under
-- ~/.amux/signatures/files, named by their SHA-256.
CREATE TABLE IF NOT EXISTS sig_docs (
    id         TEXT PRIMARY KEY,
    status     TEXT NOT NULL,             -- draft | sent | finishing | completed | declined | voided | expired
    updated_at INTEGER NOT NULL,          -- unix seconds
    body       TEXT NOT NULL,
    mac        TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sig_docs_status ON sig_docs(status, updated_at);

-- What one signer filled in: names, dates and the pictures of their signature.
CREATE TABLE IF NOT EXISTS sig_inputs (
    doc_id TEXT NOT NULL,
    signer TEXT NOT NULL,
    body   TEXT NOT NULL,
    mac    TEXT NOT NULL,
    PRIMARY KEY (doc_id, signer)
);

-- The history of a document. Each row's mac covers the row before it.
CREATE TABLE IF NOT EXISTS sig_events (
    doc_id TEXT NOT NULL,
    seq    INTEGER NOT NULL,
    body   TEXT NOT NULL,
    mac    TEXT NOT NULL,
    PRIMARY KEY (doc_id, seq)
);

-- Codes emailed to a signer, stored only as a keyed hash; and wrong tries.
CREATE TABLE IF NOT EXISTS sig_codes (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    doc_id  TEXT NOT NULL,
    link    TEXT NOT NULL,                -- signer and link version
    at      INTEGER NOT NULL,
    hash    TEXT,                         -- NULL on a wrong try's row
    tries   INTEGER NOT NULL DEFAULT 0,
    spent   INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_sig_codes ON sig_codes(doc_id, link, at);

-- A signer who proved who they are, for an hour. Only a hash is stored.
CREATE TABLE IF NOT EXISTS sig_sessions (
    hash    TEXT PRIMARY KEY,
    doc_id  TEXT NOT NULL,
    link    TEXT NOT NULL,
    expires INTEGER NOT NULL
);

-- Email still to send, or sent. Retried by the signatures job.
CREATE TABLE IF NOT EXISTS sig_mail (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    doc_id  TEXT NOT NULL,
    kind    TEXT NOT NULL,                -- invite | reminder | completed | declined | voided | expired
    signer  TEXT NOT NULL DEFAULT '',     -- a signer's id, or empty
    rcpt    TEXT NOT NULL,
    state   TEXT NOT NULL DEFAULT 'due',  -- due | sent | failed | dropped
    tries   INTEGER NOT NULL DEFAULT 0,
    next_at INTEGER NOT NULL,
    error   TEXT NOT NULL DEFAULT '',
    at      INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sig_mail ON sig_mail(state, next_at);
CREATE INDEX IF NOT EXISTS idx_sig_mail_doc ON sig_mail(doc_id);

-- A layout to use again: the file, the roles and the fields, with no people.
CREATE TABLE IF NOT EXISTS sig_templates (
    id         TEXT PRIMARY KEY,
    updated_at INTEGER NOT NULL,
    body       TEXT NOT NULL,
    mac        TEXT NOT NULL
);
