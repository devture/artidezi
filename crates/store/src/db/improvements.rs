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

impl ConnectionDb {
    /// Stores a worker's findings document for an attempt whose result is not accepted yet. A
    /// repeated offer replaces it until then. Returns whether it was stored.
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
             ON CONFLICT (attempt_id) DO UPDATE SET sha256 = excluded.sha256,
                 size = excluded.size, received_at = excluded.received_at,
                 updated_at = excluded.updated_at
             WHERE improvement_findings.state = 'received'",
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
        tx.commit()?;
        Ok(changed == 1)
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
