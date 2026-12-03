-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
-- SPDX-License-Identifier: Apache-2.0

-- The improvement reporter's cached listing of a label's open issues in one repository, which task
-- preparation freezes into assessment jobs without a forge request of its own. `remote` is
-- lowercased. `issues` is a JSON list of snapshot issues, newest first and already bounded per
-- repository; `omitted` counts the open labelled issues left out. `bot_login` is the login that
-- `opened_by_artidezi` was judged for. `listed_at` is when the last complete listing started,
-- `attempted_at` when the last listing started, successful or not, and `failure` why the last one
-- failed (cleared by a success). `refresh_due` asks the next reporting pass to list again, for
-- example after it opened or closed an issue there.
CREATE TABLE improvement_issue_snapshots (
    forge TEXT NOT NULL,
    remote TEXT NOT NULL,
    label TEXT NOT NULL,
    bot_login TEXT NOT NULL DEFAULT '',
    issues TEXT,
    omitted INTEGER NOT NULL DEFAULT 0,
    listed_at TEXT,
    attempted_at TEXT NOT NULL,
    failure TEXT,
    refresh_due INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (forge, remote, label)
);
