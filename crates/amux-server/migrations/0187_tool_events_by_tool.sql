-- 0187: find a file's creator without scanning every tool event.
--
-- ADDITIVE ONLY (shared live DB).
--
-- GET /api/file/creator reads the first Write or Edit of a path from
-- _amux_tool_events. With no index on `tool` it scanned all 250k rows (most of
-- them Bash inputs) and took 17 s on the live Mac, past the file viewer's 8 s
-- wait, so a comment's default worker read "unknown" (2026-11-29). With this
-- index it reads only the ~2,300 Write and Edit rows, in id order.
CREATE INDEX IF NOT EXISTS idx_amux_tool_events_tool ON _amux_tool_events(tool, id);
