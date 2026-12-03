-- 0190: what the CRM still lacked to replace Instantly.
--
-- ADDITIVE ONLY (shared live DB).
--
-- WHY (owner, 2026-12-02: "fully replace instantly, get rid of it entirely ...
-- look at how gtm-campaigns uses instantly as success criteria"). gtm-campaigns
-- builds an Instantly campaign with its own schedule (weekdays 09:00-16:00 in
-- one timezone) and a daily limit, then loads each lead with the copy written
-- for that person for every step (subject1, email1, email2, email3), and
-- activating it is the owner's one approval for the whole sequence.
--
-- crm_enrollments.copy: the person's own text per step, {"1": "...", "2": ...},
--   used in place of the step's template when the step is planned.
-- crm_enrollments.copy_approved_at: the owner approved the first of those
--   steps, which approves the rest as written; a later step planned from
--   unchanged copy is planned approved.
-- crm_campaigns.schedule: {"hours":"9-16","days":"1-5","tz":"America/Detroit"};
--   '' uses the server's send window (AMUX_CRM_SEND_HOURS).
-- crm_campaigns.daily_limit: emails the campaign sends a day across its
--   mailboxes; 0 is no campaign limit (each mailbox's cap still holds).
ALTER TABLE crm_enrollments ADD COLUMN copy TEXT NOT NULL DEFAULT '';
ALTER TABLE crm_enrollments ADD COLUMN copy_approved_at INTEGER;
ALTER TABLE crm_campaigns ADD COLUMN schedule TEXT NOT NULL DEFAULT '';
ALTER TABLE crm_campaigns ADD COLUMN daily_limit INTEGER NOT NULL DEFAULT 0;
