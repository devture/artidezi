-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
-- SPDX-License-Identifier: Apache-2.0

-- A user's digest subscription. Personal preferences: account reconciliation leaves them alone.
CREATE TABLE attention_subscriptions (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL,
    name TEXT NOT NULL,
    cadence TEXT NOT NULL,
    time TEXT NOT NULL,
    scope TEXT NOT NULL,
    projects TEXT NOT NULL,
    kinds TEXT NOT NULL,
    enabled INTEGER NOT NULL,
    version INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    next_run_at TEXT,
    next_run_timezone TEXT,
    last_sent_at TEXT,
    last_error TEXT,
    last_error_at TEXT
);
CREATE INDEX attention_subscriptions_user ON attention_subscriptions (user_id);

-- One scheduled digest. Its content is rebuilt from current state before every attempt.
CREATE TABLE attention_digests (
    id TEXT PRIMARY KEY,
    subscription_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    subscription_version INTEGER NOT NULL,
    destination TEXT NOT NULL,
    due_at TEXT NOT NULL,
    state TEXT NOT NULL,
    attempts INTEGER NOT NULL,
    next_attempt_at TEXT,
    note TEXT,
    items INTEGER NOT NULL DEFAULT 0,
    new_items INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    finished_at TEXT
);
CREATE UNIQUE INDEX attention_digests_pending ON attention_digests (subscription_id)
    WHERE state = 'pending';
CREATE INDEX attention_digests_subscription ON attention_digests (subscription_id, created_at);

-- The revision of each item episode that a subscription's accepted digests last listed.
CREATE TABLE attention_deliveries (
    subscription_id TEXT NOT NULL,
    subject TEXT NOT NULL,
    episode INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    delivered_at TEXT NOT NULL,
    PRIMARY KEY (subscription_id, subject, episode)
);
