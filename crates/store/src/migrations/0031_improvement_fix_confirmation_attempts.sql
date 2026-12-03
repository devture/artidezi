-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
-- SPDX-License-Identifier: Apache-2.0

-- The improvement reporter's last attempt to confirm a fix row's issue for its fix task, as a
-- JSON document: the fix task, when it was made and, while reads keep failing, since when, how
-- many, the last error and when the next attempt is due. The reporter confirms the least recently
-- attempted issues first and backs off failing ones; maintenance hands a fix whose confirmation
-- failed for too long to a person. An attempt counts only for the fix task it names.
ALTER TABLE improvement_issues ADD COLUMN fix_confirmation_attempt TEXT;
