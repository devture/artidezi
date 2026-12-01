-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
-- SPDX-License-Identifier: Apache-2.0

-- Where a subscription's digests go: `email` (the account's address) or `ntfy` (the account's
-- topic). Both are set by the operator; subscriptions only choose between them.
ALTER TABLE attention_subscriptions ADD COLUMN destination TEXT NOT NULL DEFAULT 'email';
