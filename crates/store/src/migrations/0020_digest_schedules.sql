-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
-- SPDX-License-Identifier: Apache-2.0

-- Weekly digests run on `weekday` (1 = Monday … 7 = Sunday); daily and immediate ones have none.
ALTER TABLE attention_subscriptions ADD COLUMN weekday INTEGER;
-- Remind about items that stay open every this many days; none for no reminders.
ALTER TABLE attention_subscriptions ADD COLUMN reminder_days INTEGER;
-- The batch's latest build was a reminder: nothing new, everything open listed again.
ALTER TABLE attention_digests ADD COLUMN reminder INTEGER NOT NULL DEFAULT 0;
