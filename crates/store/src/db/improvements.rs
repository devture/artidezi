// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Improvement findings documents and the issue rows derived from them.

use super::*;

const FINDINGS_COLUMNS: &str =
    "attempt_id, task_id, sha256, size, state, reason, received_at, updated_at";

fn findings_from_row(row: &Row<'_>) -> rusqlite::Result<ImprovementFindings> {
    Ok(ImprovementFindings {
        attempt_id: row.get(0)?,
        task_id: row.get(1)?,
        document: artifact_columns(row.get(2)?, row.get(3)?),
        state: enum_from_str(&row.get::<_, String>(4)?)?,
        reason: row.get(5)?,
        received_at: row
            .get::<_, Option<String>>(6)?
            .map(|at| parse_ts(&at))
            .transpose()?,
        updated_at: parse_ts(&row.get::<_, String>(7)?)?,
    })
}

const ISSUE_COLUMNS: &str = "finding_id, task_id, attempt_id, entry_index, project, repository_id,
    forge, forge_api_base_url, forge_bot_login, remote, kind, entry, covered_issue, title, state,
    issue_number, issue_url, retry_count, declined, fix_task_id, created_at, updated_at,
    next_attempt_at";

fn issue_from_row(row: &Row<'_>) -> rusqlite::Result<ImprovementIssue> {
    Ok(ImprovementIssue {
        finding_id: row.get(0)?,
        task_id: row.get(1)?,
        attempt_id: row.get(2)?,
        entry_index: row.get(3)?,
        project: row.get(4)?,
        repository_id: row.get(5)?,
        forge: row.get(6)?,
        forge_api_base_url: row.get(7)?,
        forge_bot_login: row.get(8)?,
        remote: row.get(9)?,
        kind: enum_from_str(&row.get::<_, String>(10)?)?,
        entry: enum_from_str(&row.get::<_, String>(11)?)?,
        covered_issue: row.get::<_, Option<i64>>(12)?.map(|n| n as u64),
        title: row.get(13)?,
        state: enum_from_str(&row.get::<_, String>(14)?)?,
        issue_number: row.get::<_, Option<i64>>(15)?.map(|n| n as u64),
        issue_url: row.get(16)?,
        retry_count: row.get(17)?,
        declined: row.get(18)?,
        fix_task_id: row.get(19)?,
        created_at: parse_ts(&row.get::<_, String>(20)?)?,
        updated_at: parse_ts(&row.get::<_, String>(21)?)?,
        next_attempt_at: row
            .get::<_, Option<String>>(22)?
            .map(|at| parse_ts(&at))
            .transpose()?,
    })
}

impl ConnectionDb {
    /// Part of the transaction that accepts an attempt's result, for jobs that offered
    /// improvements: a received document becomes `pending`, otherwise the findings are `missing`.
    pub(super) fn settle_findings_on_acceptance(
        tx: &rusqlite::Transaction<'_>,
        attempt: &Attempt,
    ) -> Result<()> {
        let now = ts(Timestamp::now());
        let pending = tx.execute(
            "UPDATE improvement_findings SET state = 'pending', updated_at = ?2
             WHERE attempt_id = ?1 AND state = 'received'",
            params![attempt.id, now],
        )?;
        if pending == 0 {
            let reason = "the agent's findings did not arrive";
            let missing = tx.execute(
                "INSERT OR IGNORE INTO improvement_findings
                     (attempt_id, task_id, state, reason, updated_at)
                 VALUES (?1, ?2, 'missing', ?3, ?4)",
                params![attempt.id, attempt.task_id, reason, now],
            )?;
            if missing == 1 {
                Self::insert_event(
                    tx,
                    Some(&attempt.task_id),
                    Some(&attempt.id),
                    "orchestrator",
                    "improvement.findings_missing",
                    serde_json::json!({"reason": reason}),
                )?;
            }
        }
        Ok(())
    }

    /// Pending documents, oldest first.
    pub fn pending_improvement_findings(&self, limit: u32) -> Result<Vec<ImprovementFindings>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {FINDINGS_COLUMNS} FROM improvement_findings WHERE state = 'pending'
             ORDER BY updated_at, attempt_id LIMIT ?1"
        ))?;
        Ok(stmt
            .query_map([limit], findings_from_row)?
            .collect::<std::result::Result<_, _>>()?)
    }

    /// Settles a pending document in one transaction: inserts its finding rows (each once, by
    /// finding ID), marks the document and records the event. Returns false when it was no
    /// longer pending.
    pub fn settle_improvement_findings(
        &mut self,
        attempt_id: &str,
        settlement: &FindingsSettlement,
        now: Timestamp,
    ) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let (state, reason) = match settlement {
            FindingsSettlement::Processed(_) => (FindingsState::Processed, None),
            FindingsSettlement::Rejected(reason) => (FindingsState::Rejected, Some(reason)),
            FindingsSettlement::Ignored(reason) => (FindingsState::Ignored, Some(reason)),
        };
        let task_id: Option<String> = tx
            .query_row(
                "UPDATE improvement_findings SET state = ?2, reason = ?3, updated_at = ?4
                 WHERE attempt_id = ?1 AND state = 'pending' RETURNING task_id",
                params![attempt_id, state.as_str(), reason, ts(now)],
                |row| row.get(0),
            )
            .optional()?;
        let Some(task_id) = task_id else {
            return Ok(false);
        };
        let (kind, payload) = match settlement {
            FindingsSettlement::Processed(issues) => {
                let mut stmt = tx.prepare_cached(
                    "INSERT OR IGNORE INTO improvement_issues
                         (finding_id, task_id, attempt_id, entry_index, project, repository_id,
                          forge, forge_api_base_url, forge_bot_login, remote, kind, entry,
                          covered_issue, title, state, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                             ?16, ?16)",
                )?;
                let mut inserted = 0;
                for issue in issues {
                    inserted += stmt.execute(params![
                        issue.finding_id,
                        issue.task_id,
                        issue.attempt_id,
                        issue.entry_index,
                        issue.project,
                        issue.repository_id,
                        issue.forge,
                        issue.forge_api_base_url,
                        issue.forge_bot_login,
                        issue.remote,
                        enum_to_str(&issue.kind),
                        enum_to_str(&issue.entry),
                        issue.covered_issue.map(|n| n as i64),
                        issue.title,
                        enum_to_str(&issue.state),
                        ts(now),
                    ])?;
                }
                (
                    "improvement.findings_processed",
                    serde_json::json!({"findings": issues.len(), "inserted": inserted}),
                )
            }
            FindingsSettlement::Rejected(reason) => (
                "improvement.findings_rejected",
                serde_json::json!({"reason": reason}),
            ),
            FindingsSettlement::Ignored(reason) => (
                "improvement.findings_ignored",
                serde_json::json!({"reason": reason}),
            ),
        };
        Self::insert_event(
            &tx,
            Some(&task_id),
            Some(attempt_id),
            "orchestrator",
            kind,
            payload,
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// The attempts with pending rows whose retry time, if any, has come, by their oldest such
    /// row. The caller decides per attempt whether its verdict was delivered, so that rows still
    /// waiting for it never take the place of later attempts' rows.
    pub fn reportable_improvement_attempts(&self, now: Timestamp) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT attempt_id FROM improvement_issues
             WHERE state = 'pending' AND (next_attempt_at IS NULL OR next_attempt_at <= ?1)
             GROUP BY attempt_id ORDER BY MIN(created_at), MIN(id)",
        )?;
        Ok(stmt
            .query_map([ts(now)], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?)
    }

    /// One attempt's pending rows whose retry time, if any, has come, in finding order.
    pub fn reportable_improvement_issues_of(
        &self,
        attempt_id: &str,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<ImprovementIssue>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {ISSUE_COLUMNS} FROM improvement_issues
             WHERE attempt_id = ?1 AND state = 'pending'
                 AND (next_attempt_at IS NULL OR next_attempt_at <= ?2)
             ORDER BY entry_index LIMIT ?3"
        ))?;
        Ok(stmt
            .query_map(params![attempt_id, ts(now), limit], issue_from_row)?
            .collect::<std::result::Result<_, _>>()?)
    }

    /// Moves a row from `from` to `change.state` and records its event, in one transaction.
    /// Returns false when the row was no longer in `from`.
    pub fn change_improvement_issue(
        &mut self,
        finding_id: &str,
        from: ImprovementIssueState,
        change: &ImprovementIssueChange,
        now: Timestamp,
    ) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let row: Option<(String, String)> = tx
            .query_row(
                "UPDATE improvement_issues
                 SET state = ?3, issue_number = COALESCE(?4, issue_number),
                     issue_url = COALESCE(?5, issue_url), retry_count = COALESCE(?6, retry_count),
                     next_attempt_at = ?7, updated_at = ?8
                 WHERE finding_id = ?1 AND state = ?2 RETURNING task_id, attempt_id",
                params![
                    finding_id,
                    enum_to_str(&from),
                    enum_to_str(&change.state),
                    change.issue.as_ref().map(|(number, _)| *number as i64),
                    change.issue.as_ref().map(|(_, url)| url),
                    change.retry_count,
                    change.next_attempt_at.map(ts),
                    ts(now),
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((task_id, attempt_id)) = row else {
            return Ok(false);
        };
        let mut payload = change.payload.clone();
        payload["finding_id"] = finding_id.into();
        Self::insert_event(
            &tx,
            Some(&task_id),
            Some(&attempt_id),
            "orchestrator",
            &change.event,
            payload,
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn get_improvement_issue(&self, finding_id: &str) -> Result<Option<ImprovementIssue>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {ISSUE_COLUMNS} FROM improvement_issues WHERE finding_id = ?1"
        ))?;
        Ok(stmt.query_row([finding_id], issue_from_row).optional()?)
    }

    pub fn list_improvement_issues(&self, task_id: &str) -> Result<Vec<ImprovementIssue>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {ISSUE_COLUMNS} FROM improvement_issues WHERE task_id = ?1
             ORDER BY attempt_id, entry_index"
        ))?;
        Ok(stmt
            .query_map([task_id], issue_from_row)?
            .collect::<std::result::Result<_, _>>()?)
    }

    /// Stores a worker's findings document for an attempt. The first offer is final: offering the
    /// same document again returns true without a change, and any other document returns false.
    pub fn receive_improvement_document(
        &mut self,
        attempt_id: &str,
        task_id: &str,
        document: &ArtifactRef,
        worker_id: &str,
        now: Timestamp,
    ) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "INSERT INTO improvement_findings
                 (attempt_id, task_id, sha256, size, state, received_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'received', ?5, ?5)
             ON CONFLICT (attempt_id) DO NOTHING",
            params![
                attempt_id,
                task_id,
                document.sha256,
                document.size as i64,
                ts(now)
            ],
        )?;
        if changed == 1 {
            Self::insert_event(
                &tx,
                Some(task_id),
                Some(attempt_id),
                worker_id,
                "improvement.findings_received",
                serde_json::json!({"document": document}),
            )?;
        }
        // The first offer is final, so retries cannot pile up documents in the store. Repeating
        // that same document is accepted again; any other one is refused.
        let accepted = changed == 1
            || tx
                .query_row(
                    "SELECT sha256 = ?2 AND size = ?3 FROM improvement_findings
                     WHERE attempt_id = ?1",
                    params![attempt_id, document.sha256, document.size as i64],
                    |row| row.get::<_, bool>(0),
                )
                .optional()?
                .unwrap_or(false);
        tx.commit()?;
        Ok(accepted)
    }

    pub fn improvement_findings(&self, attempt_id: &str) -> Result<Option<ImprovementFindings>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {FINDINGS_COLUMNS} FROM improvement_findings WHERE attempt_id = ?1"
                ),
                [attempt_id],
                findings_from_row,
            )
            .optional()?)
    }
}
