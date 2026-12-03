-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
-- SPDX-License-Identifier: Apache-2.0

-- Whether a subscription's digests list only items that are new to it or changed since it last
-- listed them. Earlier subscriptions keep listing everything open.
ALTER TABLE attention_subscriptions ADD COLUMN only_new INTEGER NOT NULL DEFAULT 0;
