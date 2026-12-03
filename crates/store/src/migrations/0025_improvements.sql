-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
-- SPDX-License-Identifier: Apache-2.0

-- One findings document per attempt whose job offered improvements: `received` from the worker,
-- `pending` once the attempt's result was accepted, `missing` when nothing arrived by then, and
-- `processed`, `rejected` or `ignored` (an outcome that reports no improvements) afterwards.
CREATE TABLE improvement_findings (
    attempt_id  TEXT PRIMARY KEY REFERENCES attempts (id),
    task_id     TEXT NOT NULL REFERENCES tasks (id),
    sha256      TEXT,
    size        INTEGER,
    state       TEXT NOT NULL,
    reason      TEXT,
    received_at TEXT,
    updated_at  TEXT NOT NULL
);
CREATE INDEX improvement_findings_state ON improvement_findings (state, updated_at);

-- One row per accepted finding, keyed by its immutable finding ID `<attempt id>:<index>`. The
-- frozen forge identity lets every later write repeat the authority checks against current
-- configuration.
CREATE TABLE improvement_issues (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    finding_id         TEXT NOT NULL UNIQUE,
    task_id            TEXT NOT NULL REFERENCES tasks (id),
    attempt_id         TEXT NOT NULL REFERENCES attempts (id),
    entry_index        INTEGER NOT NULL,
    project            TEXT NOT NULL,
    repository_id      TEXT NOT NULL,
    forge              TEXT NOT NULL,
    forge_api_base_url TEXT,
    forge_bot_login    TEXT,
    remote             TEXT NOT NULL,
    -- `fix` in a read_write repository, `report_only` in a listed read_only one.
    kind               TEXT NOT NULL,
    -- `new`, or `covered` with the snapshot issue it names.
    entry              TEXT NOT NULL,
    covered_issue      INTEGER,
    title              TEXT,
    state              TEXT NOT NULL,
    issue_number       INTEGER,
    issue_url          TEXT,
    retry_count        INTEGER NOT NULL DEFAULT 0,
    next_attempt_at    TEXT,
    declined           INTEGER NOT NULL DEFAULT 0,
    fix_task_id        TEXT REFERENCES tasks (id),
    observed_at        TEXT,
    observation        TEXT,
    created_at         TEXT NOT NULL,
    updated_at         TEXT NOT NULL,
    UNIQUE (attempt_id, entry_index)
);
CREATE INDEX improvement_issues_task ON improvement_issues (task_id, entry_index);
CREATE INDEX improvement_issues_state ON improvement_issues (state, project);
