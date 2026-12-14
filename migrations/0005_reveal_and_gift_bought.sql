-- Reveal date of an edition (when the gifts are handed over), the mark of the
-- "15 days left" mail, and what each giver says about their own gift.
ALTER TABLE editions ADD COLUMN reveal_at TEXT;
ALTER TABLE editions ADD COLUMN gift_reminder_sent_at TEXT;
ALTER TABLE assignments ADD COLUMN gift_bought_at TEXT;

-- The 2026 edition was created before the field existed: 31 December, 20:00 in Paris.
UPDATE editions SET reveal_at = '2026-12-31T19:00:00+00:00' WHERE year = 2026 AND imported = 0;
