-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
-- SPDX-License-Identifier: Apache-2.0

-- The issue as the improvement reporter last read it for a fix row waiting for admission, which
-- admission freezes into the fix task without a forge request of its own. `fix_context` is a JSON
-- document (the issue's URL, title and body, its latest comments and their total count, or why
-- the issue is no longer the one ArtiDezi opened for the row); `fix_context_read_at` is when the
-- read started. Try again clears both, so a new fix task never starts from an old read.
ALTER TABLE improvement_issues ADD COLUMN fix_context TEXT;
ALTER TABLE improvement_issues ADD COLUMN fix_context_read_at TEXT;
