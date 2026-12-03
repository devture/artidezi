-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
-- SPDX-License-Identifier: Apache-2.0

-- Fix scheduling of improvement issue rows. `gate` is set once the assessed change's delivery
-- settled: `landed` when an adaptation or the source merged, `not_landed` when the source closed
-- unmerged and no adaptation merged. `fix_queued_at` orders admission: rows of one assessment
-- settled together share it and form one batch. `fixed` permanently ends fix scheduling once a fix
-- PR merged. `close_comment` is a pending issue close: the comment ArtiDezi posts before closing
-- the issue, cleared once the issue is known closed.
ALTER TABLE improvement_issues ADD COLUMN gate TEXT;
ALTER TABLE improvement_issues ADD COLUMN fix_queued_at TEXT;
ALTER TABLE improvement_issues ADD COLUMN fixed INTEGER NOT NULL DEFAULT 0;
ALTER TABLE improvement_issues ADD COLUMN close_comment TEXT;
CREATE INDEX improvement_issues_fix_task ON improvement_issues (fix_task_id);
