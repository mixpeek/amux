-- 0189: the owner's clipboard history (MSG-122477, 2026-12-01: "if I copy
-- multiple things, it should have a history of what I copied").
--
-- ADDITIVE ONLY (shared live DB).
--
-- One row per distinct text: copying the same text again moves it to the top
-- (last_copied_at) and counts it (copies) rather than adding a duplicate.
-- Items a password manager marks concealed or transient are never written.
CREATE TABLE IF NOT EXISTS clipboard_history (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  sha             TEXT NOT NULL UNIQUE,
  text            TEXT NOT NULL,
  chars           INTEGER NOT NULL,
  source_app      TEXT,
  first_copied_at INTEGER NOT NULL,
  last_copied_at  INTEGER NOT NULL,
  copies          INTEGER NOT NULL DEFAULT 1,
  pinned          INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_clipboard_history_last ON clipboard_history(last_copied_at DESC);
