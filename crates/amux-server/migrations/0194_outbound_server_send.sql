-- Outbound requests the server sends itself (WhatsApp, iMessage, SMS): the
-- owner may edit the text and schedule the send, as with email (owner,
-- 2026-12-05: "run thru same outbound flow ... all the same primitives we
-- allow like scheduling"). send_at: when it goes out (NULL = on approval).
-- draft_body: the worker's text when the owner edited it. next_try_at: when a
-- send that found its channel unavailable is tried again. Additive only.
ALTER TABLE outbound_requests ADD COLUMN send_at INTEGER;
ALTER TABLE outbound_requests ADD COLUMN draft_body TEXT NOT NULL DEFAULT '';
ALTER TABLE outbound_requests ADD COLUMN next_try_at INTEGER;
CREATE INDEX IF NOT EXISTS outbound_requests_due ON outbound_requests (state, send_at);
