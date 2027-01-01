// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! The attention projection's items and users' snoozes of them.

use std::collections::{HashMap, HashSet};

use super::*;

/// Resolved episodes are kept this long, then forgotten.
const RESOLVED_RETENTION_SECONDS: i64 = 30 * 86_400;

const ITEM_COLUMNS: &str = "subject, episode, project, kind, severity, reason, revision, opened_at,
    eligible_at, resolved_at, data";

const UPSERT_SNOOZE: &str =
    "INSERT INTO attention_snoozes (user_id, subject, episode, revision, until, created_at)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
     ON CONFLICT (user_id, subject, episode) DO UPDATE SET revision = excluded.revision,
     until = excluded.until, created_at = excluded.created_at";

fn item_from_row(row: &Row<'_>) -> rusqlite::Result<AttentionItem> {
    let data: String = row.get(10)?;
    Ok(AttentionItem {
        subject: row.get(0)?,
        episode: row.get(1)?,
        project: row.get(2)?,
        kind: enum_from_str(&row.get::<_, String>(3)?)?,
        severity: enum_from_str(&row.get::<_, String>(4)?)?,
        reason: row.get(5)?,
        revision: row.get(6)?,
        opened_at: parse_ts(&row.get::<_, String>(7)?)?,
        eligible_at: parse_ts(&row.get::<_, String>(8)?)?,
        resolved_at: row
            .get::<_, Option<String>>(9)?
            .as_deref()
            .map(parse_ts)
            .transpose()?,
        // Display fields only; a record from a newer controller still lists.
        details: serde_json::from_str(&data).unwrap_or_default(),
    })
}

/// The stored fields of an open item that an observation can change.
struct OpenItem {
    episode: i64,
    project: Option<String>,
    kind: String,
    severity: String,
    reason: String,
    revision: i64,
    opened_at: Timestamp,
    eligible_at: String,
    data: String,
}

impl ConnectionDb {
    /// Replaces the open items with `observed`, all in one transaction. A subject observed again
    /// continues its open episode; one no longer observed is resolved; a new one opens an episode.
    /// Unchanged items are not written, so a quiet pass costs one read of the open items.
    pub fn apply_attention(
        &mut self,
        observed: &[AttentionObservation],
        now: Timestamp,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        let mut open: HashMap<String, OpenItem> = {
            let mut stmt = tx.prepare_cached(
                "SELECT subject, episode, project, kind, severity, reason, revision, opened_at,
                 eligible_at, data FROM attention_items WHERE resolved_at IS NULL",
            )?;
            stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    OpenItem {
                        episode: row.get(1)?,
                        project: row.get(2)?,
                        kind: row.get(3)?,
                        severity: row.get(4)?,
                        reason: row.get(5)?,
                        revision: row.get(6)?,
                        opened_at: parse_ts(&row.get::<_, String>(7)?)?,
                        eligible_at: row.get(8)?,
                        data: row.get(9)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        let mut seen = HashSet::new();
        for observation in observed {
            if !seen.insert(observation.subject.as_str()) {
                continue;
            }
            let grace = SignedDuration::from_secs(i64::from(observation.grace_seconds));
            let data = serde_json::to_string(&observation.details)?;
            let kind = enum_to_str(&observation.kind);
            let severity = enum_to_str(&observation.severity);
            match open.remove(&observation.subject) {
                Some(item) => {
                    let eligible_at = ts(item.opened_at + grace);
                    let changed = item.kind != kind || item.reason != observation.reason;
                    if !changed
                        && item.project == observation.project
                        && item.severity == severity
                        && item.eligible_at == eligible_at
                        && item.data == data
                    {
                        continue;
                    }
                    let revision = item.revision + i64::from(changed);
                    tx.prepare_cached(
                        "UPDATE attention_items SET project = ?3, kind = ?4, severity = ?5,
                         reason = ?6, revision = ?7, eligible_at = ?8, data = ?9
                         WHERE subject = ?1 AND episode = ?2",
                    )?
                    .execute(params![
                        observation.subject,
                        item.episode,
                        observation.project,
                        kind,
                        severity,
                        observation.reason,
                        revision,
                        eligible_at,
                        data
                    ])?;
                    if changed {
                        tx.prepare_cached(
                            "DELETE FROM attention_snoozes WHERE subject = ?1 AND episode = ?2",
                        )?
                        .execute(params![observation.subject, item.episode])?;
                    }
                }
                None => {
                    // Numbered per subject, never reused: forgotten items keep their numbers.
                    let episode: i64 = tx
                        .prepare_cached(
                            "INSERT INTO attention_subjects (subject, last_episode) VALUES (?1, 1)
                             ON CONFLICT (subject) DO UPDATE SET last_episode = last_episode + 1
                             RETURNING last_episode",
                        )?
                        .query_row([&observation.subject], |row| row.get(0))?;
                    let opened = observation.since.min(now);
                    tx.prepare_cached(
                        "INSERT INTO attention_items (subject, episode, project, kind, severity,
                         reason, revision, opened_at, eligible_at, data)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8, ?9)",
                    )?
                    .execute(params![
                        observation.subject,
                        episode,
                        observation.project,
                        kind,
                        severity,
                        observation.reason,
                        ts(opened),
                        ts(opened + grace),
                        data
                    ])?;
                }
            }
        }
        // What is left was not observed again: its problem ended.
        for (subject, item) in &open {
            tx.prepare_cached(
                "UPDATE attention_items SET resolved_at = ?3 WHERE subject = ?1 AND episode = ?2",
            )?
            .execute(params![subject, item.episode, ts(now)])?;
            tx.prepare_cached("DELETE FROM attention_snoozes WHERE subject = ?1 AND episode = ?2")?
                .execute(params![subject, item.episode])?;
        }
        tx.execute(
            "DELETE FROM attention_snoozes WHERE until IS NOT NULL AND until <= ?1",
            [ts(now)],
        )?;
        tx.execute(
            "DELETE FROM attention_items WHERE resolved_at IS NOT NULL AND resolved_at < ?1",
            [ts(
                now - SignedDuration::from_secs(RESOLVED_RETENTION_SECONDS)
            )],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Unresolved items, oldest first.
    pub fn list_attention_items(&self) -> Result<Vec<AttentionItem>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {ITEM_COLUMNS} FROM attention_items WHERE resolved_at IS NULL
             ORDER BY opened_at, subject"
        ))?;
        Ok(stmt
            .query_map([], item_from_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// One episode of a subject, resolved or not.
    pub fn get_attention_item(&self, subject: &str, episode: i64) -> Result<Option<AttentionItem>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {ITEM_COLUMNS} FROM attention_items WHERE subject = ?1 AND episode = ?2"
                ),
                params![subject, episode],
                item_from_row,
            )
            .optional()?)
    }

    /// Snoozes the given revision of an unresolved episode for one user, replacing an earlier
    /// snooze of it. Returns false when that episode is no longer open.
    pub fn snooze_attention(
        &mut self,
        user_id: &str,
        subject: &str,
        episode: i64,
        revision: i64,
        until: Option<Timestamp>,
        now: Timestamp,
    ) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let open: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM attention_items
             WHERE subject = ?1 AND episode = ?2 AND resolved_at IS NULL)",
            params![subject, episode],
            |row| row.get(0),
        )?;
        if open {
            tx.prepare_cached(UPSERT_SNOOZE)?.execute(params![
                user_id,
                subject,
                episode,
                revision,
                until.map(ts),
                ts(now)
            ])?;
        }
        tx.commit()?;
        Ok(open)
    }

    pub fn snooze_attention_bulk(
        &self,
        user_id: &str,
        until: Option<Timestamp>,
        now: Timestamp,
        select: impl FnOnce(
            ui_users::UiUser,
            Vec<AttentionItem>,
            Vec<AttentionSnooze>,
        ) -> Vec<AttentionItem>,
    ) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let Some(user) = self.get_ui_user(user_id)?.filter(|user| !user.disabled) else {
            return Ok(false);
        };
        let items = select(
            user,
            self.list_attention_items()?,
            self.list_attention_snoozes(user_id)?,
        );
        {
            let mut upsert = tx.prepare_cached(UPSERT_SNOOZE)?;
            let created_at = ts(now);
            let until = until.map(ts);
            for item in items {
                upsert.execute(params![
                    user_id,
                    item.subject,
                    item.episode,
                    item.revision,
                    until,
                    created_at,
                ])?;
            }
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn unsnooze_attention(&self, user_id: &str, subject: &str, episode: i64) -> Result<bool> {
        Ok(self.conn.execute(
            "DELETE FROM attention_snoozes WHERE user_id = ?1 AND subject = ?2 AND episode = ?3",
            params![user_id, subject, episode],
        )? > 0)
    }

    /// A user's snoozes, including ones that no longer hide anything.
    pub fn list_attention_snoozes(&self, user_id: &str) -> Result<Vec<AttentionSnooze>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT user_id, subject, episode, revision, until, created_at
             FROM attention_snoozes WHERE user_id = ?1",
        )?;
        let rows = stmt.query_map([user_id], |row| {
            Ok(AttentionSnooze {
                user_id: row.get(0)?,
                subject: row.get(1)?,
                episode: row.get(2)?,
                revision: row.get(3)?,
                until: row
                    .get::<_, Option<String>>(4)?
                    .as_deref()
                    .map(parse_ts)
                    .transpose()?,
                created_at: parse_ts(&row.get::<_, String>(5)?)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether the task has an event of one of `kinds`, without loading its history.
    pub fn task_has_event(&self, task_id: &str, kinds: &[&str]) -> Result<bool> {
        let mut found = false;
        for kind in kinds {
            found |= self.conn.query_row::<bool, _, _>(
                "SELECT EXISTS (SELECT 1 FROM events WHERE task_id = ?1 AND kind = ?2)",
                params![task_id, kind],
                |row| row.get(0),
            )?;
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::parse_rfc3339("2026-01-01T00:00:00Z").unwrap()
            + SignedDuration::from_secs(seconds)
    }

    fn observed(
        subject: &str,
        kind: AttentionKind,
        reason: &str,
        since: i64,
    ) -> AttentionObservation {
        AttentionObservation {
            subject: subject.into(),
            project: Some("app".into()),
            kind,
            severity: AttentionSeverity::Action,
            reason: reason.into(),
            since: at(since),
            grace_seconds: 600,
            details: AttentionDetails {
                label: subject.into(),
                ..Default::default()
            },
        }
    }

    fn open(db: &ConnectionDb, subject: &str) -> Option<AttentionItem> {
        db.list_attention_items()
            .unwrap()
            .into_iter()
            .find(|item| item.subject == subject)
    }

    #[test]
    fn episodes_continue_until_resolved_and_revisions_follow_meaning() {
        let mut db = ConnectionDb::open_in_memory().unwrap();
        let first = observed("source:a", AttentionKind::Stuck, "delivery_retry", 0);
        db.apply_attention(std::slice::from_ref(&first), at(100))
            .unwrap();
        let item = open(&db, "source:a").unwrap();
        assert_eq!((item.episode, item.revision), (1, 1));
        assert_eq!(item.opened_at, at(0));
        assert_eq!(item.eligible_at, at(600));
        assert!(!item.eligible(at(599)) && item.eligible(at(600)));

        // A later observation with a newer "since" (a retry, a new task) keeps the episode and its
        // opening; display changes are not a new revision.
        let mut again = observed("source:a", AttentionKind::Stuck, "delivery_retry", 500);
        again.details.untrusted_title = "Update dependency".into();
        db.apply_attention(std::slice::from_ref(&again), at(700))
            .unwrap();
        let item = open(&db, "source:a").unwrap();
        assert_eq!((item.episode, item.revision), (1, 1));
        assert_eq!(item.opened_at, at(0));
        assert_eq!(item.details.untrusted_title, "Update dependency");

        // Retries used up: a decision now, same episode, a new revision and that kind's grace.
        let mut decision = observed("source:a", AttentionKind::Decision, "failed_run", 900);
        decision.grace_seconds = 60;
        db.apply_attention(std::slice::from_ref(&decision), at(1000))
            .unwrap();
        let item = open(&db, "source:a").unwrap();
        assert_eq!((item.episode, item.revision), (1, 2));
        assert_eq!(item.eligible_at, at(60));

        db.apply_attention(&[], at(2000)).unwrap();
        assert!(open(&db, "source:a").is_none());
        let resolved = db.get_attention_item("source:a", 1).unwrap().unwrap();
        assert_eq!(resolved.resolved_at, Some(at(2000)));

        // A new episode never opens in the future.
        db.apply_attention(
            &[observed(
                "source:a",
                AttentionKind::Stuck,
                "waiting_for_ci",
                9000,
            )],
            at(3000),
        )
        .unwrap();
        let item = open(&db, "source:a").unwrap();
        assert_eq!((item.episode, item.revision), (2, 1));
        assert_eq!(item.opened_at, at(3000));
    }

    #[test]
    fn snoozes_end_with_time_a_new_revision_or_a_new_episode() {
        let mut db = ConnectionDb::open_in_memory().unwrap();
        let decision = observed("task:t", AttentionKind::Decision, "question", 0);
        db.apply_attention(std::slice::from_ref(&decision), at(0))
            .unwrap();
        let item = open(&db, "task:t").unwrap();

        assert!(
            db.snooze_attention("ann", "task:t", 1, 1, Some(at(100)), at(0))
                .unwrap()
        );
        assert!(
            db.snooze_attention("bob", "task:t", 1, 1, None, at(0))
                .unwrap()
        );
        assert!(
            !db.snooze_attention("ann", "task:t", 2, 1, None, at(0))
                .unwrap()
        );
        let snoozes = db.list_attention_snoozes("ann").unwrap();
        assert_eq!(snoozes.len(), 1);
        assert!(snoozes[0].hides(&item, at(99)));
        assert!(
            !snoozes[0].hides(&item, at(100)),
            "an expired snooze shows the item again"
        );
        let bob = &db.list_attention_snoozes("bob").unwrap()[0];
        assert!(
            bob.hides(&item, at(1_000_000)),
            "until it changes has no time limit"
        );

        // Expired snoozes are removed by the next projection; unchanged items keep the others.
        db.apply_attention(std::slice::from_ref(&decision), at(200))
            .unwrap();
        assert!(db.list_attention_snoozes("ann").unwrap().is_empty());
        assert_eq!(db.list_attention_snoozes("bob").unwrap().len(), 1);

        // A snooze of an older revision than the current one doesn't hide it.
        let stale = AttentionSnooze {
            revision: 0,
            ..bob.clone()
        };
        assert!(!stale.hides(&item, at(200)));

        // A meaningful change ends every snooze of the episode.
        db.apply_attention(
            &[observed(
                "task:t",
                AttentionKind::Decision,
                "delivery_stopped",
                0,
            )],
            at(300),
        )
        .unwrap();
        let changed = open(&db, "task:t").unwrap();
        assert_eq!(changed.revision, 2);
        assert!(!bob.hides(&changed, at(300)));
        assert!(db.list_attention_snoozes("bob").unwrap().is_empty());

        // So does the end of the episode; a new episode starts unsnoozed.
        assert!(
            db.snooze_attention("bob", "task:t", 1, 2, None, at(300))
                .unwrap()
        );
        db.apply_attention(&[], at(400)).unwrap();
        assert!(db.list_attention_snoozes("bob").unwrap().is_empty());
        db.apply_attention(std::slice::from_ref(&decision), at(500))
            .unwrap();
        assert_eq!(open(&db, "task:t").unwrap().episode, 2);

        assert!(
            db.snooze_attention("bob", "task:t", 2, 1, None, at(500))
                .unwrap()
        );
        assert!(db.unsnooze_attention("bob", "task:t", 2).unwrap());
        assert!(!db.unsnooze_attention("bob", "task:t", 2).unwrap());
    }

    #[test]
    fn resolved_episodes_are_forgotten_after_thirty_days() {
        let mut db = ConnectionDb::open_in_memory().unwrap();
        db.apply_attention(
            &[observed("pool:p", AttentionKind::System, "no_worker", 0)],
            at(0),
        )
        .unwrap();
        db.apply_attention(&[], at(10)).unwrap();
        db.apply_attention(&[], at(10 + 30 * 86_400 - 1)).unwrap();
        assert!(db.get_attention_item("pool:p", 1).unwrap().is_some());
        db.apply_attention(&[], at(11 + 30 * 86_400)).unwrap();
        assert!(db.get_attention_item("pool:p", 1).unwrap().is_none());

        // A later occurrence still gets a number of its own, so an old snooze form for the
        // forgotten episode cannot snooze it.
        let later = at(40 * 86_400);
        db.apply_attention(
            &[observed("pool:p", AttentionKind::System, "no_worker", 0)],
            later,
        )
        .unwrap();
        let item = open(&db, "pool:p").unwrap();
        assert_eq!((item.episode, item.revision), (2, 1));
        assert!(
            !db.snooze_attention("ann", "pool:p", 1, 1, None, later)
                .unwrap()
        );
        assert!(db.list_attention_snoozes("ann").unwrap().is_empty());
    }

    #[test]
    fn a_pass_without_changes_writes_nothing_even_with_thousands_of_items() {
        let mut db = ConnectionDb::open_in_memory().unwrap();
        let items: Vec<_> = (0..5_000)
            .map(|n| observed(&format!("source:{n}"), AttentionKind::Stuck, "blocker", 0))
            .collect();
        db.apply_attention(&items, at(0)).unwrap();
        assert_eq!(db.list_attention_items().unwrap().len(), 5_000);

        let before = db.conn.total_changes();
        let started = std::time::Instant::now();
        db.apply_attention(&items, at(60)).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(
            db.conn.total_changes(),
            before,
            "unchanged items are not rewritten"
        );
        // Generous, to stay reliable on slow machines.
        assert!(elapsed.as_secs() < 2, "{elapsed:?}");

        // One change writes one row.
        let mut changed = items.clone();
        changed[42].reason = "delivery_retry".into();
        db.apply_attention(&changed, at(120)).unwrap();
        assert_eq!(db.conn.total_changes(), before + 1);
        assert_eq!(open(&db, "source:42").unwrap().revision, 2);
    }
}
