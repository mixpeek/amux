-- Where a take was spoken (owner, 2026-12-17, MSG-155286: everything that
-- dictates goes through the one dictation service, "so every take is logged").
-- The Mac bar already sent `source` and `app` and the server dropped both, so a
-- row could not say which of the callers it came from, and a caller that never
-- arrived could not be told from one nobody used.
--   source: mac_global (the floating bar), mac_app (the composer, recognized by
--           the Mac app), web, ios_app, ios_keyboard, voice_note, converse.
--           Empty for takes from before this column.
--   app:    the app the words were typed into, when the caller knows it.
ALTER TABLE dictation_history ADD COLUMN source TEXT NOT NULL DEFAULT '';
ALTER TABLE dictation_history ADD COLUMN app TEXT NOT NULL DEFAULT '';
