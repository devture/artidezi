-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
-- SPDX-License-Identifier: Apache-2.0

-- The improvement reporter's last confirmation of a fix row's issue for its fix task, which the
-- controller requires before an effect on the issue's behalf without a forge request of its own.
-- `fix_confirmation` is a JSON document (the fix task and attempt it was read for, and why the
-- issue is no longer the one ArtiDezi opened for the row, if it is not); `fix_confirmed_at` is
-- when the read started. A confirmation counts only for the task and attempt it names.
ALTER TABLE improvement_issues ADD COLUMN fix_confirmation TEXT;
ALTER TABLE improvement_issues ADD COLUMN fix_confirmed_at TEXT;
