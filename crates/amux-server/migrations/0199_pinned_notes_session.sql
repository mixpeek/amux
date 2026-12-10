-- Pin files to a worker (owner, 2026-12-10). NULL session = an owner pin with
-- no worker, which is every row written before this column existed.
ALTER TABLE pinned_notes ADD COLUMN session TEXT;
CREATE INDEX IF NOT EXISTS idx_pinned_notes_session ON pinned_notes(session) WHERE session IS NOT NULL;
