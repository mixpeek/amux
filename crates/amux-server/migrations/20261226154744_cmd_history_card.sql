-- Messages by the card they were captured on. capture_reconcile asks this once
-- per open capture card, and with no index each ask read the whole of
-- cmd_history: 52,147 rows on 2026-12-26, of which 1,002 have a card.
CREATE INDEX IF NOT EXISTS idx_cmd_history_card ON cmd_history(card_id) WHERE card_id IS NOT NULL;
