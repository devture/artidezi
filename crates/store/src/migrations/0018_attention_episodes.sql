-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
-- SPDX-License-Identifier: Apache-2.0

-- The last episode of each subject. It outlives the subject's forgotten items, so a later episode
-- never reuses an earlier one's number and an old snooze form cannot reach a new occurrence.
CREATE TABLE attention_subjects (
    subject TEXT PRIMARY KEY,
    last_episode INTEGER NOT NULL
);
INSERT INTO attention_subjects (subject, last_episode)
    SELECT subject, MAX(episode) FROM attention_items GROUP BY subject;

CREATE INDEX attention_items_resolved ON attention_items (resolved_at)
    WHERE resolved_at IS NOT NULL;
