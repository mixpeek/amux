-- The device's id for a dictation clip (app.js outbox id). A phone that lost
-- the connection after the server transcribed and saved a take, but before the
-- answer arrived, sent the same clip again and got a second transcription and a
-- second history row (owner, 2026-12-12: offline and spotty networks must lose
-- nothing and duplicate nothing). A resend of a saved clip now returns the saved
-- row. Empty for takes from before this column and for callers that send none.
ALTER TABLE dictation_history ADD COLUMN clip TEXT NOT NULL DEFAULT '';
CREATE UNIQUE INDEX IF NOT EXISTS dictation_history_clip ON dictation_history (clip) WHERE clip <> '';
