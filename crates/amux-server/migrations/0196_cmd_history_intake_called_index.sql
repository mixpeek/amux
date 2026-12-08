-- The intake budget check, SELECT SUM(intake_attempts) FROM cmd_history
-- WHERE intake_called_at > ?, runs inside a serialized write on every message
-- capture (board_lifecycle::capture_inner) and scanned the whole table:
-- 54,504 rows, 0.28-0.74 s with the writer held (profile 2026-12-07, desktop).
CREATE INDEX IF NOT EXISTS idx_cmd_history_intake_called ON cmd_history(intake_called_at);
