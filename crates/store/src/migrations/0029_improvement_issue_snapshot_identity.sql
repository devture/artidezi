-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
-- SPDX-License-Identifier: Apache-2.0

-- The forge instance a cached issue listing was taken from: the forge's provider and its API base
-- URL (without a trailing slash), next to `bot_login`. A listing counts only for a job whose
-- repository was resolved against the same instance. Listings stored before these columns have
-- empty ones, which match no instance, so they are listed again.
ALTER TABLE improvement_issue_snapshots ADD COLUMN provider TEXT NOT NULL DEFAULT '';
ALTER TABLE improvement_issue_snapshots ADD COLUMN api_base_url TEXT NOT NULL DEFAULT '';
