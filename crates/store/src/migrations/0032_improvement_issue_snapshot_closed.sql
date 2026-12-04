-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
-- SPDX-License-Identifier: Apache-2.0

-- The labelled issues of a cached listing that closed recently without a fix ArtiDezi knows of:
-- `closed_issues` is a JSON list of snapshot issues with their closing time, newest closed first
-- and already bounded per repository; `closed_omitted` counts those left out. A listing counts as
-- complete only with both its open and its closed issues, so listings stored before these columns
-- are taken again in the next reporting pass.
ALTER TABLE improvement_issue_snapshots ADD COLUMN closed_issues TEXT;
ALTER TABLE improvement_issue_snapshots ADD COLUMN closed_omitted INTEGER NOT NULL DEFAULT 0;
UPDATE improvement_issue_snapshots SET refresh_due = 1;
