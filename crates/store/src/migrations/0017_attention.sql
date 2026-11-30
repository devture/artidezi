-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
-- SPDX-License-Identifier: Apache-2.0

-- What needs a person, derived by maintenance from the other tables. One row per subject and
-- episode: an unresolved period that retries, rebases and new tasks continue.
CREATE TABLE attention_items (
    subject TEXT NOT NULL,
    episode INTEGER NOT NULL,
    project TEXT,
    kind TEXT NOT NULL,
    severity TEXT NOT NULL,
    reason TEXT NOT NULL,
    revision INTEGER NOT NULL,
    opened_at TEXT NOT NULL,
    eligible_at TEXT NOT NULL,
    resolved_at TEXT,
    data TEXT NOT NULL,
    PRIMARY KEY (subject, episode)
);
CREATE UNIQUE INDEX attention_items_open ON attention_items (subject) WHERE resolved_at IS NULL;

-- A user's snooze of one episode. It applies only while the item keeps the snoozed revision.
CREATE TABLE attention_snoozes (
    user_id TEXT NOT NULL,
    subject TEXT NOT NULL,
    episode INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    until TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (user_id, subject, episode)
);
