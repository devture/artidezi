-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
-- SPDX-License-Identifier: Apache-2.0

-- A repository that attention observes: when it was enrolled, its next pass, listing watermarks
-- and updater health. Keyed by forge and lowercased remote; forgotten when no project watches it.
CREATE TABLE observed_repositories (
    repository TEXT PRIMARY KEY,
    data TEXT NOT NULL
);

-- Issues and pull requests of observed repositories, as their listings last reported them.
CREATE TABLE observed_threads (
    repository TEXT NOT NULL,
    number INTEGER NOT NULL,
    open INTEGER NOT NULL,
    updated_at TEXT NOT NULL,
    data TEXT NOT NULL,
    PRIMARY KEY (repository, number)
);
CREATE INDEX observed_threads_open ON observed_threads (open, repository);

-- How fresh each kind of observation of a repository is, for coverage and diagnostics.
CREATE TABLE observation_signals (
    repository TEXT NOT NULL,
    signal TEXT NOT NULL,
    status TEXT NOT NULL,
    enrolled_at TEXT NOT NULL,
    last_attempt_at TEXT NOT NULL,
    last_success_at TEXT,
    detail TEXT,
    PRIMARY KEY (repository, signal)
);
