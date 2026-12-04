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
    next_attempt_at, gate, fix_queued_at, fixed, close_comment, observed_at, observation";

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
        gate: row
            .get::<_, Option<String>>(23)?
            .map(|gate| enum_from_str(&gate))
            .transpose()?,
        fix_queued_at: row
            .get::<_, Option<String>>(24)?
            .map(|at| parse_ts(&at))
            .transpose()?,
        fixed: row.get(25)?,
        close_comment: row.get(26)?,
        observed_at: row
            .get::<_, Option<String>>(27)?
            .map(|at| parse_ts(&at))
            .transpose()?,
        observation: row.get(28)?,
    })
}

/// A non-terminal task `t`.
const LIVE_TASK: &str = "t.state NOT IN ('done', 'closed')";

/// A fix task `t` that takes a slot: one that is not terminal, unless it needs a
/// person and its latest attempt is no accepted result still to be delivered (a proposal or "no
/// longer applies"). A fix that failed or asked a question must not stall its project's other fixes
/// until someone gets to it.
const SLOT_TASK: &str = "t.state NOT IN ('done', 'closed')
    AND (t.state <> 'needs_human' OR EXISTS (
        SELECT 1 FROM attempts a
        WHERE a.task_id = t.id AND a.state = 'valid'
            AND a.outcome IN ('proposal', 'approve_untouched')
            AND a.number = (SELECT MAX(b.number) FROM attempts b WHERE b.task_id = t.id)))";

/// Whether the fix task in column `task` is still in hand: it is not terminal, a recorded fix PR of
/// it is open, or it planned a publication that has neither a recorded PR nor a later recovery read
/// (`fix.publication_recovered`). Such a plan may stand for a PR whose creation response was lost.
/// The controller looks after such rows, and **Try again** waits for them.
fn fix_in_hand(task: &str) -> String {
    fix_condition(task, LIVE_TASK)
}

/// Whether the fix task in column `task` holds its row's slot: like [`fix_in_hand`], except that
/// a task that needs a person holds it only with an accepted result to deliver ([`SLOT_TASK`]).
/// An open fix PR or an unresolved publication plan holds it whatever the task's state.
fn fix_holds_slot(task: &str) -> String {
    fix_condition(task, SLOT_TASK)
}

fn fix_condition(task: &str, task_state: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM tasks t WHERE t.id = {task} AND {task_state})
          OR EXISTS (SELECT 1 FROM merge_requests m WHERE m.task_id = {task} AND m.state = 'open')
          OR EXISTS (SELECT 1 FROM events p
                     WHERE p.task_id = {task} AND p.kind = 'manual_publication.planned'
                         AND NOT EXISTS (
                             SELECT 1 FROM merge_requests m
                             WHERE m.task_id = p.task_id
                                 AND m.repository_id = json_extract(p.payload, '$.repository'))
                         AND NOT EXISTS (
                             SELECT 1 FROM events q
                             WHERE q.task_id = p.task_id AND q.id > p.id
                                 AND q.kind = 'fix.publication_recovered'
                                 AND json_extract(q.payload, '$.repository')
                                     = json_extract(p.payload, '$.repository'))))"
    )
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
        let row: Option<(String, String, String, String)> = tx
            .query_row(
                "UPDATE improvement_issues
                 SET state = ?3, issue_number = COALESCE(?4, issue_number),
                     issue_url = COALESCE(?5, issue_url), retry_count = COALESCE(?6, retry_count),
                     next_attempt_at = ?7, updated_at = ?8,
                     close_comment = CASE WHEN ?3 = 'open' THEN close_comment END,
                     observation = CASE WHEN ?3 = ?2 THEN observation END
                 WHERE finding_id = ?1 AND state = ?2 RETURNING task_id, attempt_id, forge, remote",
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
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((task_id, attempt_id, forge, remote)) = row else {
            return Ok(false);
        };
        if let Some((number, _)) = &change.issue {
            Self::read_improvement_thread_again(&tx, &forge, &remote, *number)?;
        }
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

    /// An observed thread stored before its row recorded it as an improvement issue was taken for a
    /// bot's issue, whose conversation is not read: its history is read again, so people's replies
    /// on it count. Keyed like observation's repositories.
    fn read_improvement_thread_again(
        tx: &Connection,
        forge: &str,
        remote: &str,
        number: u64,
    ) -> Result<()> {
        let repository = format!("{forge}/{}", remote.to_lowercase());
        let data: Option<String> = tx
            .query_row(
                "SELECT data FROM observed_threads WHERE repository = ?1 AND number = ?2",
                params![repository, number as i64],
                |row| row.get(0),
            )
            .optional()?;
        let Some(data) = data else {
            return Ok(());
        };
        let mut thread: StoredThread = serde_json::from_str(&data)?;
        if !thread.history_known || thread.history_due {
            return Ok(());
        }
        thread.history_due = true;
        tx.execute(
            "UPDATE observed_threads SET data = ?3 WHERE repository = ?1 AND number = ?2",
            params![repository, number as i64, serde_json::to_string(&thread)?],
        )?;
        Ok(())
    }

    /// Every issue number recorded for an improvement row, with its forge, remote, assessment and
    /// repository, for observation to tell ArtiDezi's improvement issues from its other threads.
    pub fn improvement_issue_numbers(&self) -> Result<Vec<ImprovementIssueNumber>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT DISTINCT forge, remote, issue_number, task_id, repository_id
             FROM improvement_issues WHERE issue_number IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ImprovementIssueNumber {
                forge: row.get(0)?,
                remote: row.get(1)?,
                number: row.get::<_, i64>(2)? as u64,
                task_id: row.get(3)?,
                repository_id: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Assessing tasks with fix rows that wait for the assessed change's delivery to settle, by
    /// their oldest such row.
    pub fn unsettled_fix_tasks(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT task_id FROM improvement_issues
             WHERE kind = 'fix' AND state = 'open' AND gate IS NULL AND fixed = 0
             GROUP BY task_id ORDER BY MIN(id)",
        )?;
        Ok(stmt
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?)
    }

    /// Records that the assessed change's delivery settled, for every open fix row of the task
    /// still waiting for it, in one transaction with its event. They join the admission queue
    /// together, as one batch. Returns how many rows it settled.
    pub fn settle_fix_gate(
        &mut self,
        task_id: &str,
        gate: FixGate,
        payload: serde_json::Value,
        now: Timestamp,
    ) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let settled = tx.execute(
            "UPDATE improvement_issues SET gate = ?2, fix_queued_at = ?3, updated_at = ?3
             WHERE task_id = ?1 AND kind = 'fix' AND state = 'open' AND gate IS NULL
                 AND fixed = 0",
            params![task_id, enum_to_str(&gate), ts(now)],
        )?;
        if settled > 0 {
            let mut payload = payload;
            payload["gate"] = enum_to_str(&gate).into();
            payload["rows"] = settled.into();
            Self::insert_event(
                &tx,
                Some(task_id),
                None,
                "orchestrator",
                "improvement.delivery_settled",
                payload,
            )?;
        }
        tx.commit()?;
        Ok(settled)
    }

    /// Rows of a project that take a fix slot: a fix task that is not terminal (one that needs a
    /// person only with an accepted result to deliver), a recorded fix PR that is still open,
    /// whatever its task's state, or an unresolved publication plan. A row counts once. In the
    /// order their fixes were queued.
    pub fn fix_slot_holders(&self, project: &str) -> Result<Vec<ImprovementIssue>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {ISSUE_COLUMNS} FROM improvement_issues r
             WHERE r.project = ?1 AND r.fix_task_id IS NOT NULL AND {}
             ORDER BY r.fix_queued_at, r.task_id, r.entry_index",
            fix_holds_slot("r.fix_task_id")
        ))?;
        Ok(stmt
            .query_map([project], issue_from_row)?
            .collect::<std::result::Result<_, _>>()?)
    }

    /// How many fix slots of a project are taken: [`Self::fix_slot_holders`] counted, so that
    /// admission and the pages that explain it agree.
    pub fn fix_slots_taken(&self, project: &str) -> Result<u32> {
        Ok(self.fix_slot_holders(project)?.len() as u32)
    }

    /// Whether a fix task holds its row's slot, by the rule [`Self::fix_slot_holders`] counts.
    pub fn fix_task_holds_slot(&self, fix_task_id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            &format!("SELECT {}", fix_holds_slot("?1")),
            [fix_task_id],
            |row| row.get(0),
        )?)
    }

    /// Rows of a project waiting for a fix task, in admission order: open, fixable, settled, not
    /// fixed or declined, without a fix task. Consecutive rows sharing their task and queue time
    /// form one batch.
    pub fn waiting_fix_rows(&self, project: &str) -> Result<Vec<ImprovementIssue>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {ISSUE_COLUMNS} FROM improvement_issues
             WHERE project = ?1 AND kind = 'fix' AND state = 'open' AND gate IS NOT NULL
                 AND fixed = 0 AND declined = 0 AND fix_task_id IS NULL
             ORDER BY fix_queued_at, task_id, entry_index"
        ))?;
        Ok(stmt
            .query_map([project], issue_from_row)?
            .collect::<std::result::Result<_, _>>()?)
    }

    /// Stores the reporter's read of a waiting fix row's issue, unless the row stopped waiting
    /// meanwhile. Returns whether it stored it.
    pub fn store_fix_context(
        &self,
        finding_id: &str,
        context: &FixContext,
        read_at: Timestamp,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE improvement_issues SET fix_context = ?2, fix_context_read_at = ?3
             WHERE finding_id = ?1 AND kind = 'fix' AND state = 'open' AND fix_task_id IS NULL",
            params![finding_id, serde_json::to_string(context)?, ts(read_at)],
        )? == 1)
    }

    /// The reporter's last read of a row's issue for admission, with the time it started.
    pub fn fix_context(&self, finding_id: &str) -> Result<Option<(FixContext, Timestamp)>> {
        let row: Option<(Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT fix_context, fix_context_read_at FROM improvement_issues
                 WHERE finding_id = ?1",
                [finding_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((Some(context), Some(read_at))) = row else {
            return Ok(None);
        };
        Ok(Some((serde_json::from_str(&context)?, parse_ts(&read_at)?)))
    }

    /// Stores the reporter's confirmation of a fix row's issue, unless the row is no longer open
    /// or has another fix task now. Returns whether it stored it.
    pub fn store_fix_confirmation(
        &self,
        finding_id: &str,
        confirmation: &FixConfirmation,
        read_at: Timestamp,
    ) -> Result<bool> {
        let attempt = FixConfirmationAttempt::succeeded(&confirmation.task_id, read_at);
        Ok(self.conn.execute(
            "UPDATE improvement_issues
             SET fix_confirmation = ?3, fix_confirmed_at = ?4, fix_confirmation_attempt = ?5
             WHERE finding_id = ?1 AND kind = 'fix' AND state = 'open' AND fix_task_id = ?2",
            params![
                finding_id,
                confirmation.task_id,
                serde_json::to_string(confirmation)?,
                ts(read_at),
                serde_json::to_string(&attempt)?,
            ],
        )? == 1)
    }

    /// Stores the reporter's failed attempt to confirm a fix row's issue, unless the row is no
    /// longer open or has another fix task now. Returns whether it stored it.
    pub fn record_fix_confirmation_failure(
        &self,
        finding_id: &str,
        attempt: &FixConfirmationAttempt,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE improvement_issues SET fix_confirmation_attempt = ?3
             WHERE finding_id = ?1 AND kind = 'fix' AND state = 'open' AND fix_task_id = ?2",
            params![finding_id, attempt.task_id, serde_json::to_string(attempt)?],
        )? == 1)
    }

    /// The reporter's last attempt to confirm a fix row's issue, for whichever fix task it names.
    pub fn fix_confirmation_attempt(
        &self,
        finding_id: &str,
    ) -> Result<Option<FixConfirmationAttempt>> {
        let attempt: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT fix_confirmation_attempt FROM improvement_issues WHERE finding_id = ?1",
                [finding_id],
                |row| row.get(0),
            )
            .optional()?;
        attempt
            .flatten()
            .map(|attempt| Ok(serde_json::from_str(&attempt)?))
            .transpose()
    }

    /// The reporter's last confirmation of a fix row's issue, with the time its read started.
    pub fn fix_confirmation(
        &self,
        finding_id: &str,
    ) -> Result<Option<(FixConfirmation, Timestamp)>> {
        let row: Option<(Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT fix_confirmation, fix_confirmed_at FROM improvement_issues
                 WHERE finding_id = ?1",
                [finding_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((Some(confirmation), Some(read_at))) = row else {
            return Ok(None);
        };
        Ok(Some((
            serde_json::from_str(&confirmation)?,
            parse_ts(&read_at)?,
        )))
    }

    /// Admits one batch: creates each fix task with its first attempt and links it to its row, all
    /// in one transaction. Each entry names the time of the issue read its task was built from;
    /// nothing is stored when any row is no longer waiting or its issue was read again since.
    pub fn admit_fix_batch(
        &mut self,
        batch: &[(String, Task, Attempt, Timestamp)],
    ) -> Result<bool> {
        let tx = self.conn.transaction()?;
        for (finding_id, task, attempt, read_at) in batch {
            let row: Option<(String, String)> = tx
                .query_row(
                    "SELECT task_id, attempt_id FROM improvement_issues
                     WHERE finding_id = ?1 AND kind = 'fix' AND state = 'open'
                         AND gate IS NOT NULL AND fixed = 0 AND declined = 0
                         AND fix_task_id IS NULL AND fix_context_read_at = ?2",
                    params![finding_id, ts(*read_at)],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((assessment, attempt_id)) = row else {
                return Ok(false);
            };
            Self::insert_task_in(&tx, task)?;
            Self::insert_attempt_in(&tx, attempt)?;
            tx.execute(
                "UPDATE improvement_issues SET fix_task_id = ?2, retry_count = 0,
                     next_attempt_at = NULL, observation = NULL, updated_at = ?3
                 WHERE finding_id = ?1",
                params![finding_id, task.id, ts(task.created_at)],
            )?;
            Self::insert_event(
                &tx,
                Some(&assessment),
                Some(&attempt_id),
                "orchestrator",
                "fix.admitted",
                serde_json::json!({"finding_id": finding_id, "fix_task": task.id}),
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// The row a fix task fixes.
    pub fn fix_row_of(&self, fix_task_id: &str) -> Result<Option<ImprovementIssue>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {ISSUE_COLUMNS} FROM improvement_issues WHERE fix_task_id = ?1"
        ))?;
        Ok(stmt.query_row([fix_task_id], issue_from_row).optional()?)
    }

    /// Changes the fix fields of a row whose current fix task is `fix_task_id` (`None`: whatever
    /// it is) and records the event on the assessing task, in one transaction. Returns false when
    /// the row has another fix task now.
    pub fn change_fix_row(
        &mut self,
        finding_id: &str,
        fix_task_id: Option<&str>,
        change: &FixRowChange,
        now: Timestamp,
    ) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let changed = Self::change_fix_row_in(&tx, finding_id, fix_task_id, change, now)?;
        tx.commit()?;
        Ok(changed)
    }

    fn change_fix_row_in(
        tx: &Connection,
        finding_id: &str,
        fix_task_id: Option<&str>,
        change: &FixRowChange,
        now: Timestamp,
    ) -> Result<bool> {
        let set_comment = change.close_comment.is_some();
        let row: Option<(String, String)> = tx
            .query_row(
                "UPDATE improvement_issues
                 SET fixed = MAX(fixed, ?3), declined = COALESCE(?4, declined),
                     close_comment = CASE WHEN ?5 THEN ?6 ELSE close_comment END,
                     retry_count = CASE WHEN ?5 THEN 0 ELSE retry_count END,
                     next_attempt_at = CASE WHEN ?5 THEN NULL ELSE next_attempt_at END,
                     observation = COALESCE(?7, observation), updated_at = ?8
                 WHERE finding_id = ?1 AND (?2 IS NULL OR fix_task_id = ?2)
                 RETURNING task_id, attempt_id",
                params![
                    finding_id,
                    fix_task_id,
                    change.fixed,
                    change.declined,
                    set_comment,
                    change.close_comment.clone().flatten(),
                    change.observation,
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
            tx,
            Some(&task_id),
            Some(&attempt_id),
            &change.actor,
            &change.event,
            payload,
        )?;
        Ok(true)
    }

    /// Records a fix PR's observed terminal state with what follows from it, in one transaction:
    /// the PR's receipt (which queues a merged PR's branch cleanup), its event on the fix task, the
    /// row's change and the fix task's new state. A crash never leaves a terminal receipt whose
    /// outcome is missing, which reconciliation would skip for good. Nothing is stored when the
    /// task can no longer make the transition.
    pub fn record_fix_pr_outcome(&mut self, outcome: &FixPrOutcome) -> Result<()> {
        let tx = self.conn.transaction()?;
        let mr = &outcome.merge_request;
        Self::upsert_merge_request_in(&tx, mr)?;
        Self::insert_event(
            &tx,
            Some(&mr.task_id),
            outcome.attempt_id.as_deref(),
            "orchestrator",
            &outcome.event,
            outcome.payload.clone(),
        )?;
        if let Some((finding_id, change)) = &outcome.row {
            Self::change_fix_row_in(&tx, finding_id, Some(&mr.task_id), change, mr.updated_at)?;
        }
        if let Some((state, actor)) = &outcome.task_state {
            Self::set_task_state_in(&tx, &mr.task_id, *state, actor)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Queues a new fix task for an open row whose last fix ended without an open fix PR: the
    /// row leaves its fix task, is no longer declined and joins the queue as a batch of its own.
    /// Returns false when the row does not qualify.
    pub fn retry_fix(&mut self, finding_id: &str, actor: &str, now: Timestamp) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let previous: Option<Option<String>> = tx
            .query_row(
                "SELECT fix_task_id FROM improvement_issues WHERE finding_id = ?1",
                [finding_id],
                |row| row.get(0),
            )
            .optional()?;
        let row: Option<(String, String)> = tx
            .query_row(
                &format!(
                    "UPDATE improvement_issues
                     SET fix_task_id = NULL, declined = 0, fix_queued_at = ?2,
                         retry_count = 0, next_attempt_at = NULL, observation = NULL,
                         fix_context = NULL, fix_context_read_at = NULL, updated_at = ?2
                     WHERE finding_id = ?1 AND kind = 'fix' AND state = 'open' AND fixed = 0
                         AND (fix_task_id IS NOT NULL OR declined = 1)
                         AND NOT {}
                     RETURNING task_id, attempt_id",
                    fix_in_hand("improvement_issues.fix_task_id")
                ),
                params![finding_id, ts(now)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let previous = previous.flatten();
        let Some((task_id, attempt_id)) = row else {
            return Ok(false);
        };
        Self::insert_event(
            &tx,
            Some(&task_id),
            Some(&attempt_id),
            actor,
            "fix.retry_requested",
            serde_json::json!({"finding_id": finding_id, "previous_fix_task": previous}),
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Rows whose issue is not known to be closed, for reconciliation: every opened row.
    pub fn open_improvement_issues(&self) -> Result<Vec<ImprovementIssue>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {ISSUE_COLUMNS} FROM improvement_issues
             WHERE state = 'open' AND issue_number IS NOT NULL
             ORDER BY project, forge, remote, id"
        ))?;
        Ok(stmt
            .query_map([], issue_from_row)?
            .collect::<std::result::Result<_, _>>()?)
    }

    /// Open rows with a pending issue close whose retry time, if any, has come, oldest first.
    pub fn issue_closes_due(&self, now: Timestamp, limit: u32) -> Result<Vec<ImprovementIssue>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {ISSUE_COLUMNS} FROM improvement_issues
             WHERE state = 'open' AND close_comment IS NOT NULL
                 AND (next_attempt_at IS NULL OR next_attempt_at <= ?1)
             ORDER BY updated_at, id LIMIT ?2"
        ))?;
        Ok(stmt
            .query_map(params![ts(now), limit], issue_from_row)?
            .collect::<std::result::Result<_, _>>()?)
    }

    /// Notes a reconciliation read on a row, without an event.
    pub fn observe_improvement_issue(
        &self,
        finding_id: &str,
        observation: Option<&str>,
        now: Timestamp,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE improvement_issues SET observed_at = ?2, observation = ?3
             WHERE finding_id = ?1",
            params![finding_id, ts(now), observation],
        )?;
        Ok(())
    }

    /// Notes on a row in `state` why it was left as it is, without an event, a read or a retry:
    /// with `defer_until`, its next delivery or close also waits until then. Returns false when
    /// the row was no longer in `state`.
    pub fn leave_improvement_issue(
        &self,
        finding_id: &str,
        state: ImprovementIssueState,
        observation: &str,
        defer_until: Option<Timestamp>,
        now: Timestamp,
    ) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE improvement_issues
             SET observation = ?3, next_attempt_at = COALESCE(?4, next_attempt_at),
                 updated_at = CASE WHEN ?4 IS NULL THEN updated_at ELSE ?5 END
             WHERE finding_id = ?1 AND state = ?2",
            params![
                finding_id,
                enum_to_str(&state),
                observation,
                defer_until.map(ts),
                ts(now)
            ],
        )?;
        Ok(changed == 1)
    }

    /// Rows whose fix is still in hand, whatever their state: those whose fix tasks, fix PRs or
    /// unresolved publication plans may need the controller's attention. A fix task that needs a
    /// person is among them also when it no longer holds a slot.
    pub fn improvement_issues_with_fixes(&self) -> Result<Vec<ImprovementIssue>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {ISSUE_COLUMNS} FROM improvement_issues r
             WHERE fix_task_id IS NOT NULL AND {}
             ORDER BY id",
            fix_in_hand("r.fix_task_id")
        ))?;
        Ok(stmt
            .query_map([], issue_from_row)?
            .collect::<std::result::Result<_, _>>()?)
    }

    pub fn get_improvement_issue(&self, finding_id: &str) -> Result<Option<ImprovementIssue>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {ISSUE_COLUMNS} FROM improvement_issues WHERE finding_id = ?1"
        ))?;
        Ok(stmt.query_row([finding_id], issue_from_row).optional()?)
    }

    /// The findings documents of a task's attempts, by attempt.
    pub fn task_improvement_findings(&self, task_id: &str) -> Result<Vec<ImprovementFindings>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {FINDINGS_COLUMNS} FROM improvement_findings WHERE task_id = ?1
             ORDER BY updated_at, attempt_id"
        ))?;
        Ok(stmt
            .query_map([task_id], findings_from_row)?
            .collect::<std::result::Result<_, _>>()?)
    }

    /// Findings documents rejected as a whole or missing since `since`, oldest first.
    pub fn troubled_improvement_findings(
        &self,
        since: Timestamp,
    ) -> Result<Vec<ImprovementFindings>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {FINDINGS_COLUMNS} FROM improvement_findings
             WHERE state IN ('rejected', 'missing') AND updated_at >= ?1
             ORDER BY updated_at, attempt_id"
        ))?;
        Ok(stmt
            .query_map([ts(since)], findings_from_row)?
            .collect::<std::result::Result<_, _>>()?)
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

    /// Every row, newest first: the Improvements page and the attention projection.
    pub fn all_improvement_issues(&self) -> Result<Vec<ImprovementIssue>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {ISSUE_COLUMNS} FROM improvement_issues ORDER BY id DESC"
        ))?;
        Ok(stmt
            .query_map([], issue_from_row)?
            .collect::<std::result::Result<_, _>>()?)
    }

    /// How many issues ArtiDezi opened are still open, per project.
    pub fn open_improvement_issue_counts(&self) -> Result<std::collections::BTreeMap<String, u64>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT project, COUNT(*) FROM improvement_issues
             WHERE state = 'open' AND issue_number IS NOT NULL GROUP BY project",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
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

    /// The cached issue listing of a label in one repository, if any.
    pub fn improvement_issue_snapshot(
        &self,
        forge: &str,
        remote: &str,
        label: &str,
    ) -> Result<Option<ImprovementIssueSnapshot>> {
        let row = self
            .conn
            .query_row(
                "SELECT forge, remote, label, bot_login, issues, omitted, listed_at, attempted_at,
                     failure, refresh_due, provider, api_base_url, closed_issues, closed_omitted
                 FROM improvement_issue_snapshots
                 WHERE forge = ?1 AND remote = ?2 AND label = ?3",
                params![forge, remote.to_lowercase(), label],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, u32>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        row.get::<_, bool>(9)?,
                        row.get::<_, String>(10)?,
                        row.get::<_, String>(11)?,
                        row.get::<_, Option<String>>(12)?,
                        row.get::<_, u32>(13)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            forge,
            remote,
            label,
            bot_login,
            issues,
            omitted,
            listed_at,
            attempted_at,
            failure,
            refresh_due,
            provider,
            api_base_url,
            closed_issues,
            closed_omitted,
        )) = row
        else {
            return Ok(None);
        };
        Ok(Some(ImprovementIssueSnapshot {
            forge,
            remote,
            label,
            bot_login,
            provider,
            api_base_url,
            issues: issues
                .map(|issues| serde_json::from_str(&issues))
                .transpose()?,
            omitted,
            closed_issues: closed_issues
                .map(|issues| serde_json::from_str(&issues))
                .transpose()?,
            closed_omitted,
            listed_at: listed_at.as_deref().map(parse_ts).transpose()?,
            attempted_at: parse_ts(&attempted_at)?,
            failure,
            refresh_due,
        }))
    }

    /// Stores a complete listing, or records a failed one (without `issues`) while keeping the
    /// last complete listing with the instance and login it was taken for. Either way the
    /// requested refresh is done.
    pub fn store_improvement_issue_snapshot(
        &self,
        snapshot: &ImprovementIssueSnapshot,
    ) -> Result<()> {
        let issues = snapshot
            .issues
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let closed_issues = snapshot
            .closed_issues
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        self.conn.execute(
            "INSERT INTO improvement_issue_snapshots
                 (forge, remote, label, bot_login, issues, omitted, listed_at, attempted_at, failure,
                  refresh_due, provider, api_base_url, closed_issues, closed_omitted)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10, ?11, ?12, ?13)
             ON CONFLICT (forge, remote, label) DO UPDATE SET
                 bot_login = CASE WHEN excluded.issues IS NULL THEN bot_login ELSE excluded.bot_login END,
                 provider = CASE WHEN excluded.issues IS NULL THEN provider ELSE excluded.provider END,
                 api_base_url =
                     CASE WHEN excluded.issues IS NULL THEN api_base_url ELSE excluded.api_base_url END,
                 issues = COALESCE(excluded.issues, issues),
                 omitted = CASE WHEN excluded.issues IS NULL THEN omitted ELSE excluded.omitted END,
                 closed_issues =
                     CASE WHEN excluded.issues IS NULL THEN closed_issues ELSE excluded.closed_issues END,
                 closed_omitted =
                     CASE WHEN excluded.issues IS NULL THEN closed_omitted ELSE excluded.closed_omitted END,
                 listed_at = COALESCE(excluded.listed_at, listed_at),
                 attempted_at = excluded.attempted_at,
                 failure = excluded.failure,
                 refresh_due = 0",
            params![
                snapshot.forge,
                snapshot.remote.to_lowercase(),
                snapshot.label,
                snapshot.bot_login,
                issues,
                snapshot.omitted,
                snapshot.listed_at.map(ts),
                ts(snapshot.attempted_at),
                snapshot.failure,
                snapshot.provider,
                snapshot.api_base_url.trim_end_matches('/'),
                closed_issues,
                snapshot.closed_omitted,
            ],
        )?;
        Ok(())
    }

    /// Rows whose issue in `remote` on `forge` (compared ignoring case) was fixed: a fix PR for it
    /// merged.
    pub fn fixed_improvement_issues(
        &self,
        forge: &str,
        remote: &str,
    ) -> Result<Vec<ImprovementIssue>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {ISSUE_COLUMNS} FROM improvement_issues
             WHERE forge = ?1 AND lower(remote) = lower(?2) AND fixed = 1
                 AND issue_number IS NOT NULL"
        ))?;
        Ok(stmt
            .query_map(params![forge, remote], issue_from_row)?
            .collect::<std::result::Result<_, _>>()?)
    }

    /// Drops one cached listing, for example one taken from another forge instance than the one
    /// configured now.
    pub fn forget_improvement_issue_snapshot(
        &self,
        forge: &str,
        remote: &str,
        label: &str,
    ) -> Result<()> {
        self.conn.execute(
            "DELETE FROM improvement_issue_snapshots
             WHERE forge = ?1 AND remote = ?2 AND label = ?3",
            params![forge, remote.to_lowercase(), label],
        )?;
        Ok(())
    }

    /// Asks the next reporting pass to list the repository's issues again, for every label.
    pub fn request_improvement_issue_snapshot_refresh(
        &self,
        forge: &str,
        remote: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE improvement_issue_snapshots SET refresh_due = 1
             WHERE forge = ?1 AND remote = ?2",
            params![forge, remote.to_lowercase()],
        )?;
        Ok(())
    }

    /// Drops cached listings that configuration no longer asks for: every row not in `keep`
    /// (forge, lowercased remote, label).
    pub fn retain_improvement_issue_snapshots(
        &self,
        keep: &[(String, String, String)],
    ) -> Result<()> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT forge, remote, label FROM improvement_issue_snapshots")?;
        let stored: Vec<(String, String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<std::result::Result<_, _>>()?;
        for key in stored {
            if !keep.contains(&key) {
                self.conn.execute(
                    "DELETE FROM improvement_issue_snapshots
                     WHERE forge = ?1 AND remote = ?2 AND label = ?3",
                    params![key.0, key.1, key.2],
                )?;
            }
        }
        Ok(())
    }
}
