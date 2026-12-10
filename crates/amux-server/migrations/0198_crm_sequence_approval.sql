-- 0198: one approval per sequence.
--
-- ADDITIVE ONLY (shared live DB).
--
-- WHY (owner, 2026-12-09 22:19: "I want to be able to click approve for the
-- sequence and all go out without me approving individual emails/LinkedIn
-- stuff etc. if it's tied to a sequence"). api/crm_seq_approval.rs.
--
-- crm_sequences.approved_version: a hash of what the owner approved (the
--   steps with their channel, action, day and template, the sending
--   mailboxes, the assignee, the campaign). A material change makes the
--   current hash differ, and nothing more goes out until it is approved again.
-- crm_sequences.approved_contacts: {"PPL-1": "<copy hash>"}: the people the
--   approval covers, each with a hash of their own copy ('' for none). A person
--   enrolled later, or whose copy changed, waits for an approval of them alone.
-- crm_sequences.paused_at/paused_by: the owner's kill switch. Nothing is
--   approved, sent or typed for a paused sequence.
-- crm_touches.seq_hold: the owner opened this one touch to hold it; it waits
--   for a per-item approval even though its sequence is approved.
-- crm_touches.seq_held_reason: why the sequence's automatic approval held it
--   (a rail: opt-out, bounce, mailbox cap, no Subject, the voice check).
-- crm_touches.window_opened_at: its worker began the send; the browser window
--   for its site (api/outbound.rs window_in) runs from here, so an approval
--   from yesterday never goes stale.
ALTER TABLE crm_sequences ADD COLUMN approved_by TEXT NOT NULL DEFAULT '';
ALTER TABLE crm_sequences ADD COLUMN approved_at INTEGER;
ALTER TABLE crm_sequences ADD COLUMN approved_version TEXT NOT NULL DEFAULT '';
ALTER TABLE crm_sequences ADD COLUMN approved_contacts TEXT NOT NULL DEFAULT '{}';
ALTER TABLE crm_sequences ADD COLUMN paused_at INTEGER;
ALTER TABLE crm_sequences ADD COLUMN paused_by TEXT NOT NULL DEFAULT '';
ALTER TABLE crm_touches ADD COLUMN seq_hold INTEGER NOT NULL DEFAULT 0;
ALTER TABLE crm_touches ADD COLUMN seq_held_reason TEXT NOT NULL DEFAULT '';
ALTER TABLE crm_touches ADD COLUMN window_opened_at INTEGER;

-- Who approved what: every approve, pause and resume, with the version, the
-- audience it covered and the summary the owner saw.
CREATE TABLE IF NOT EXISTS crm_sequence_approvals (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    sequence_id TEXT NOT NULL,
    action      TEXT NOT NULL,              -- approved, paused, resumed
    version     TEXT NOT NULL DEFAULT '',
    by          TEXT NOT NULL DEFAULT '',
    at          INTEGER NOT NULL,
    audience    INTEGER NOT NULL DEFAULT 0,
    summary     TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS idx_crm_sequence_approvals_seq ON crm_sequence_approvals(sequence_id, at);
