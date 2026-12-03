// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Digest subscriptions, their scheduled batches and what each subscription delivered.

use super::*;
use crate::db::UiUser;

/// Finished batches are kept this long as delivery history.
const DIGEST_HISTORY_SECONDS: i64 = 90 * 86_400;

const SUBSCRIPTION_COLUMNS: &str = "id, user_id, name, cadence, time, scope, projects, kinds,
    enabled, version, created_at, updated_at, next_run_at, next_run_timezone, last_sent_at,
    last_error, last_error_at, weekday, reminder_days, destination, only_new";

const DIGEST_COLUMNS: &str = "id, subscription_id, user_id, subscription_version, destination,
    due_at, state, attempts, next_attempt_at, note, items, new_items, created_at, finished_at,
    reminder";

fn json_column<T: serde::de::DeserializeOwned + Default>(text: &str) -> T {
    // Written by this or a newer controller; an unreadable list counts as empty.
    serde_json::from_str(text).unwrap_or_default()
}

fn optional_ts(value: Option<String>) -> rusqlite::Result<Option<Timestamp>> {
    value.as_deref().map(parse_ts).transpose()
}

fn subscription_from_row(row: &Row<'_>) -> rusqlite::Result<AttentionSubscription> {
    Ok(AttentionSubscription {
        id: row.get(0)?,
        user_id: row.get(1)?,
        name: row.get(2)?,
        destination: enum_from_str(&row.get::<_, String>(19)?)?,
        cadence: enum_from_str(&row.get::<_, String>(3)?)?,
        time: row.get(4)?,
        weekday: row.get(17)?,
        scope: enum_from_str(&row.get::<_, String>(5)?)?,
        projects: json_column(&row.get::<_, String>(6)?),
        kinds: json_column(&row.get::<_, String>(7)?),
        reminder_days: row.get(18)?,
        only_new: row.get(20)?,
        enabled: row.get(8)?,
        version: row.get(9)?,
        created_at: parse_ts(&row.get::<_, String>(10)?)?,
        updated_at: parse_ts(&row.get::<_, String>(11)?)?,
        next_run_at: optional_ts(row.get(12)?)?,
        next_run_timezone: row.get(13)?,
        last_sent_at: optional_ts(row.get(14)?)?,
        last_error: row.get(15)?,
        last_error_at: optional_ts(row.get(16)?)?,
    })
}

/// Records items as delivered to a subscription without sending them, keeping any earlier record:
/// an item delivered before at an older revision still counts as changed.
fn record_baseline(
    tx: &rusqlite::Transaction<'_>,
    subscription: &str,
    baseline: &[DeliveredItem],
    now: Timestamp,
) -> Result<()> {
    for item in baseline {
        tx.prepare_cached(
            "INSERT INTO attention_deliveries (subscription_id, subject, episode, revision,
             delivered_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (subscription_id, subject, episode) DO NOTHING",
        )?
        .execute(params![
            subscription,
            item.subject,
            item.episode,
            item.revision,
            ts(now)
        ])?;
    }
    Ok(())
}

fn digest_from_row(row: &Row<'_>) -> rusqlite::Result<DigestBatch> {
    Ok(DigestBatch {
        id: row.get(0)?,
        subscription_id: row.get(1)?,
        user_id: row.get(2)?,
        subscription_version: row.get(3)?,
        destination: row.get(4)?,
        due_at: parse_ts(&row.get::<_, String>(5)?)?,
        state: enum_from_str(&row.get::<_, String>(6)?)?,
        attempts: row.get(7)?,
        next_attempt_at: optional_ts(row.get(8)?)?,
        note: row.get(9)?,
        items: row.get(10)?,
        new_items: row.get(11)?,
        reminder: row.get(14)?,
        created_at: parse_ts(&row.get::<_, String>(12)?)?,
        finished_at: optional_ts(row.get(13)?)?,
    })
}

/// The next run of a subscription and the time zone it was computed in.
pub type NextRun<'a> = (Option<Timestamp>, Option<&'a str>);

/// Everything one attempt of a pending batch is built from, read in one transaction.
#[derive(Clone, Debug)]
pub struct DigestSnapshot {
    pub batch: DigestBatch,
    pub subscription: Option<AttentionSubscription>,
    pub user: Option<UiUser>,
    /// Unresolved items, oldest first.
    pub items: Vec<AttentionItem>,
    /// The user's snoozes.
    pub snoozes: Vec<AttentionSnooze>,
    /// What the subscription's accepted digests listed.
    pub delivered: Vec<DeliveredItem>,
}

/// Everything a test of a subscription is built from, read in one transaction.
#[derive(Clone, Debug)]
pub struct SubscriptionSnapshot {
    pub subscription: AttentionSubscription,
    pub user: Option<UiUser>,
    /// Unresolved items, oldest first.
    pub items: Vec<AttentionItem>,
    pub snoozes: Vec<AttentionSnooze>,
    pub delivered: Vec<DeliveredItem>,
}

/// What a claimed batch was built for and contains.
#[derive(Clone, Copy, Debug)]
pub struct DigestClaim<'a> {
    pub subscription_version: i64,
    pub user_revision: i64,
    pub destination: &'a str,
    pub items: u32,
    pub new_items: u32,
    pub reminder: bool,
}

impl ConnectionDb {
    /// Subscriptions of one user, or of everyone, oldest first.
    pub fn list_attention_subscriptions(
        &self,
        user_id: Option<&str>,
    ) -> Result<Vec<AttentionSubscription>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {SUBSCRIPTION_COLUMNS} FROM attention_subscriptions
             WHERE ?1 IS NULL OR user_id = ?1 ORDER BY created_at, id"
        ))?;
        Ok(stmt
            .query_map([user_id], subscription_from_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn get_attention_subscription(&self, id: &str) -> Result<Option<AttentionSubscription>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {SUBSCRIPTION_COLUMNS} FROM attention_subscriptions WHERE id = ?1"
                ),
                [id],
                subscription_from_row,
            )
            .optional()?)
    }

    /// Adds a subscription unless the user already has `limit` of them. `baseline` counts as
    /// already delivered to it, in the same transaction.
    pub fn create_attention_subscription(
        &mut self,
        user_id: &str,
        settings: &SubscriptionSettings,
        next: NextRun<'_>,
        limit: usize,
        baseline: &[DeliveredItem],
        now: Timestamp,
    ) -> Result<Option<String>> {
        let tx = self.conn.transaction()?;
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM attention_subscriptions WHERE user_id = ?1",
            [user_id],
            |row| row.get(0),
        )?;
        if count as usize >= limit {
            return Ok(None);
        }
        let id = crate::new_id("subscription");
        tx.execute(
            "INSERT INTO attention_subscriptions (id, user_id, name, cadence, time, scope, projects,
             kinds, enabled, version, created_at, updated_at, next_run_at, next_run_timezone,
             weekday, reminder_days, destination, only_new)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, 1, ?9, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                id,
                user_id,
                settings.name,
                enum_to_str(&settings.cadence),
                settings.time,
                enum_to_str(&settings.scope),
                serde_json::to_string(&settings.projects)?,
                serde_json::to_string(&settings.kinds)?,
                ts(now),
                next.0.map(ts),
                next.1,
                settings.weekday,
                settings.reminder_days,
                enum_to_str(&settings.destination),
                settings.only_new
            ],
        )?;
        record_baseline(&tx, &id, baseline, now)?;
        tx.commit()?;
        Ok(Some(id))
    }

    /// Changes a subscription the user owns, if it still has `version`. `baseline` counts as
    /// already delivered to it, in the same transaction and only if the change is made.
    #[allow(clippy::too_many_arguments)]
    pub fn update_attention_subscription(
        &mut self,
        user_id: &str,
        id: &str,
        version: i64,
        settings: &SubscriptionSettings,
        next: NextRun<'_>,
        baseline: &[DeliveredItem],
        now: Timestamp,
    ) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE attention_subscriptions SET name = ?4, cadence = ?5, time = ?6, scope = ?7,
             projects = ?8, kinds = ?9, version = version + 1, updated_at = ?10,
             next_run_at = ?11, next_run_timezone = ?12, weekday = ?13, reminder_days = ?14,
             destination = ?15, only_new = ?16
             WHERE id = ?1 AND user_id = ?2 AND version = ?3",
            params![
                id,
                user_id,
                version,
                settings.name,
                enum_to_str(&settings.cadence),
                settings.time,
                enum_to_str(&settings.scope),
                serde_json::to_string(&settings.projects)?,
                serde_json::to_string(&settings.kinds)?,
                ts(now),
                next.0.map(ts),
                next.1,
                settings.weekday,
                settings.reminder_days,
                enum_to_str(&settings.destination),
                settings.only_new
            ],
        )? > 0;
        if changed {
            record_baseline(&tx, id, baseline, now)?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Pauses or resumes a subscription the user owns, if it still has `version`.
    pub fn set_attention_subscription_enabled(
        &self,
        user_id: &str,
        id: &str,
        version: i64,
        enabled: bool,
        next: NextRun<'_>,
        now: Timestamp,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE attention_subscriptions SET enabled = ?4, version = version + 1,
             updated_at = ?5, next_run_at = ?6, next_run_timezone = ?7
             WHERE id = ?1 AND user_id = ?2 AND version = ?3",
            params![
                id,
                user_id,
                version,
                enabled,
                ts(now),
                next.0.map(ts),
                next.1
            ],
        )? > 0)
    }

    /// Deletes a subscription the user owns with its history, if it still has `version`.
    pub fn delete_attention_subscription(
        &mut self,
        user_id: &str,
        id: &str,
        version: i64,
    ) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let deleted = tx.execute(
            "DELETE FROM attention_subscriptions WHERE id = ?1 AND user_id = ?2 AND version = ?3",
            params![id, user_id, version],
        )? > 0;
        if deleted {
            tx.execute(
                "DELETE FROM attention_digests WHERE subscription_id = ?1",
                [id],
            )?;
            tx.execute(
                "DELETE FROM attention_deliveries WHERE subscription_id = ?1",
                [id],
            )?;
        }
        tx.commit()?;
        Ok(deleted)
    }

    /// Records a recomputed next run without counting as a change of the subscription.
    pub fn reschedule_attention_subscription(
        &self,
        id: &str,
        version: i64,
        next: NextRun<'_>,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE attention_subscriptions SET next_run_at = ?3, next_run_timezone = ?4
             WHERE id = ?1 AND version = ?2",
            params![id, version, next.0.map(ts), next.1],
        )? > 0)
    }

    /// Moves a due subscription to its next run and queues a batch for the run that came due,
    /// unless one is still pending. Returns the new batch's ID.
    pub fn enqueue_attention_digest(
        &mut self,
        subscription: &AttentionSubscription,
        due_at: Timestamp,
        next: NextRun<'_>,
        destination: &str,
        now: Timestamp,
    ) -> Result<Option<String>> {
        let tx = self.conn.transaction()?;
        let current = tx.execute(
            "UPDATE attention_subscriptions SET next_run_at = ?3, next_run_timezone = ?4
             WHERE id = ?1 AND version = ?2 AND enabled",
            params![
                subscription.id,
                subscription.version,
                next.0.map(ts),
                next.1
            ],
        )? > 0;
        let pending: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM attention_digests
             WHERE subscription_id = ?1 AND state = 'pending')",
            [&subscription.id],
            |row| row.get(0),
        )?;
        let id = (current && !pending).then(|| crate::new_id("digest"));
        if let Some(id) = &id {
            tx.execute(
                "INSERT INTO attention_digests (id, subscription_id, user_id, subscription_version,
                 destination, due_at, state, attempts, next_attempt_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', 0, ?7, ?7)",
                params![
                    id,
                    subscription.id,
                    subscription.user_id,
                    subscription.version,
                    destination,
                    ts(due_at),
                    ts(now)
                ],
            )?;
        }
        tx.commit()?;
        Ok(id)
    }

    /// Subscriptions with a pending batch.
    pub fn pending_attention_digest_subscriptions(
        &self,
    ) -> Result<std::collections::HashSet<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT subscription_id FROM attention_digests WHERE state = 'pending'",
        )?;
        Ok(stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Pending batches whose next attempt is due, oldest first.
    pub fn due_attention_digests(&self, now: Timestamp) -> Result<Vec<DigestBatch>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {DIGEST_COLUMNS} FROM attention_digests
             WHERE state = 'pending' AND next_attempt_at <= ?1 ORDER BY next_attempt_at, id"
        ))?;
        Ok(stmt
            .query_map([ts(now)], digest_from_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn get_attention_digest(&self, id: &str) -> Result<Option<DigestBatch>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {DIGEST_COLUMNS} FROM attention_digests WHERE id = ?1"),
                [id],
                digest_from_row,
            )
            .optional()?)
    }

    /// A user's batches, newest first.
    pub fn list_attention_digests(&self, user_id: &str, limit: u32) -> Result<Vec<DigestBatch>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {DIGEST_COLUMNS} FROM attention_digests WHERE user_id = ?1
             ORDER BY created_at DESC, id DESC LIMIT ?2"
        ))?;
        Ok(stmt
            .query_map(params![user_id, limit], digest_from_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// The latest batch of each of a user's subscriptions, however many batches other
    /// subscriptions created since, newest first.
    pub fn latest_attention_digests(&self, user_id: &str) -> Result<Vec<DigestBatch>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {DIGEST_COLUMNS} FROM (SELECT *, ROW_NUMBER() OVER (
                 PARTITION BY subscription_id ORDER BY created_at DESC, id DESC) AS position
             FROM attention_digests WHERE user_id = ?1)
             WHERE position = 1 ORDER BY created_at DESC, id DESC"
        ))?;
        Ok(stmt
            .query_map([user_id], digest_from_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// What a subscription's accepted digests listed.
    pub fn attention_deliveries(&self, subscription_id: &str) -> Result<Vec<DeliveredItem>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT subject, episode, revision FROM attention_deliveries WHERE subscription_id = ?1",
        )?;
        Ok(stmt
            .query_map([subscription_id], |row| {
                Ok(DeliveredItem {
                    subject: row.get(0)?,
                    episode: row.get(1)?,
                    revision: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Reads a pending batch with everything its next attempt is built from, in one transaction,
    /// or none when the batch is no longer pending.
    pub fn attention_digest_snapshot(&self, id: &str) -> Result<Option<DigestSnapshot>> {
        let tx = self.conn.unchecked_transaction()?;
        let batch = self
            .get_attention_digest(id)?
            .filter(|batch| batch.state == DigestState::Pending);
        let Some(batch) = batch else {
            return Ok(None);
        };
        let snapshot = DigestSnapshot {
            subscription: self.get_attention_subscription(&batch.subscription_id)?,
            user: self.get_ui_user(&batch.user_id)?,
            items: self.list_attention_items()?,
            snoozes: self.list_attention_snoozes(&batch.user_id)?,
            delivered: self.attention_deliveries(&batch.subscription_id)?,
            batch,
        };
        tx.commit()?;
        Ok(Some(snapshot))
    }

    /// Reads a subscription with everything a message for it is built from, in one transaction.
    pub fn attention_subscription_snapshot(
        &self,
        id: &str,
    ) -> Result<Option<SubscriptionSnapshot>> {
        let tx = self.conn.unchecked_transaction()?;
        let Some(subscription) = self.get_attention_subscription(id)? else {
            return Ok(None);
        };
        let snapshot = SubscriptionSnapshot {
            user: self.get_ui_user(&subscription.user_id)?,
            items: self.list_attention_items()?,
            snoozes: self.list_attention_snoozes(&subscription.user_id)?,
            delivered: self.attention_deliveries(id)?,
            subscription,
        };
        tx.commit()?;
        Ok(Some(snapshot))
    }

    /// Whether a subscription still has `version` and belongs to `user_id`, and the account is
    /// enabled at `user_revision`: what a message was built from has not changed.
    pub fn attention_subscription_current(
        &self,
        id: &str,
        version: i64,
        user_id: &str,
        user_revision: i64,
    ) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM attention_subscriptions s JOIN ui_users u
             ON u.id = s.user_id WHERE s.id = ?1 AND s.version = ?2 AND s.user_id = ?3
             AND NOT u.disabled AND u.revision = ?4)",
            params![id, version, user_id, user_revision],
            |row| row.get(0),
        )?)
    }

    /// Releases a pending batch for sending if what it was built from is still current: the
    /// subscription exists, is enabled and has the given version, and the account is enabled with
    /// the given revision. Records the build on the batch. Returns false, changing nothing, when
    /// any of it changed in the meantime.
    pub fn claim_attention_digest(&self, id: &str, claim: &DigestClaim<'_>) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE attention_digests SET subscription_version = ?2, destination = ?3, items = ?4,
             new_items = ?5, reminder = ?7
             WHERE id = ?1 AND state = 'pending'
             AND EXISTS (SELECT 1 FROM attention_subscriptions s
                 WHERE s.id = attention_digests.subscription_id
                 AND s.user_id = attention_digests.user_id AND s.enabled AND s.version = ?2)
             AND EXISTS (SELECT 1 FROM ui_users u
                 WHERE u.id = attention_digests.user_id AND NOT u.disabled AND u.revision = ?6)",
            params![
                id,
                claim.subscription_version,
                claim.destination,
                claim.items,
                claim.new_items,
                claim.user_revision,
                claim.reminder
            ],
        )? > 0)
    }

    /// Moves a pending batch's next attempt later, without counting an attempt.
    pub fn defer_attention_digest(&self, id: &str, until: Timestamp) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE attention_digests SET next_attempt_at = ?2
             WHERE id = ?1 AND state = 'pending' AND next_attempt_at < ?2",
            params![id, ts(until)],
        )? > 0)
    }

    pub fn cancel_attention_digest(&self, id: &str, note: &str, now: Timestamp) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE attention_digests SET state = 'cancelled', note = ?2, next_attempt_at = NULL,
             finished_at = ?3 WHERE id = ?1 AND state = 'pending'",
            params![id, note, ts(now)],
        )? > 0)
    }

    /// The mail server accepted the batch: its listed items count as delivered.
    pub fn attention_digest_sent(
        &mut self,
        id: &str,
        listed: &[DeliveredItem],
        now: Timestamp,
    ) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let subscription: Option<String> = tx
            .query_row(
                "UPDATE attention_digests SET state = 'sent', attempts = attempts + 1,
                 next_attempt_at = NULL, note = NULL, finished_at = ?2
                 WHERE id = ?1 AND state = 'pending' RETURNING subscription_id",
                params![id, ts(now)],
                |row| row.get(0),
            )
            .optional()?;
        let Some(subscription) = subscription else {
            return Ok(false);
        };
        for item in listed {
            tx.prepare_cached(
                "INSERT INTO attention_deliveries (subscription_id, subject, episode, revision,
                 delivered_at) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (subscription_id, subject, episode) DO UPDATE SET
                 revision = excluded.revision, delivered_at = excluded.delivered_at",
            )?
            .execute(params![
                subscription,
                item.subject,
                item.episode,
                item.revision,
                ts(now)
            ])?;
        }
        tx.execute(
            "UPDATE attention_subscriptions SET last_sent_at = ?2, last_error = NULL,
             last_error_at = NULL WHERE id = ?1",
            params![subscription, ts(now)],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// A failed attempt: retried at `retry_at`, or failed for good without one.
    pub fn attention_digest_failed(
        &mut self,
        id: &str,
        error: &str,
        retry_at: Option<Timestamp>,
        now: Timestamp,
    ) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let subscription: Option<String> = tx
            .query_row(
                "UPDATE attention_digests SET attempts = attempts + 1, note = ?2,
                 state = CASE WHEN ?3 IS NULL THEN 'failed' ELSE 'pending' END,
                 next_attempt_at = ?3, finished_at = CASE WHEN ?3 IS NULL THEN ?4 END
                 WHERE id = ?1 AND state = 'pending' RETURNING subscription_id",
                params![id, error, retry_at.map(ts), ts(now)],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(subscription) = &subscription {
            tx.execute(
                "UPDATE attention_subscriptions SET last_error = ?2, last_error_at = ?3
                 WHERE id = ?1",
                params![subscription, error, ts(now)],
            )?;
        }
        tx.commit()?;
        Ok(subscription.is_some())
    }

    /// Forgets old finished batches, and deliveries of items that were forgotten themselves.
    pub fn prune_attention_digests(&self, now: Timestamp) -> Result<()> {
        self.conn.execute(
            "DELETE FROM attention_digests WHERE state != 'pending' AND finished_at < ?1",
            [ts(now - SignedDuration::from_secs(DIGEST_HISTORY_SECONDS))],
        )?;
        self.conn.execute(
            "DELETE FROM attention_deliveries WHERE NOT EXISTS (SELECT 1 FROM attention_items i
             WHERE i.subject = attention_deliveries.subject
             AND i.episode = attention_deliveries.episode)",
            [],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::Db;
    use crate::model::*;

    #[test]
    fn each_subscription_keeps_its_latest_batch_however_many_others_follow() {
        let db = Db::open_in_memory().unwrap();
        let insert = |id: &str, subscription: &str, state: &str, created: u32| {
            db.connection()
                .conn
                .execute(
                    "INSERT INTO attention_digests (id, subscription_id, user_id,
                     subscription_version, destination, due_at, state, attempts, items, new_items,
                     created_at) VALUES (?1, ?2, 'ann', 1, 'ann@example.com', ?3, ?4, 1, 0, 0, ?3)",
                    rusqlite::params![
                        id,
                        subscription,
                        format!(
                            "2026-01-01T00:{:02}:{:02}.000000Z",
                            created / 60,
                            created % 60
                        ),
                        state
                    ],
                )
                .unwrap();
        };
        insert("weekly-old", "weekly", "sent", 0);
        insert("weekly-failed", "weekly", "failed", 1);
        for n in 0..120 {
            insert(&format!("daily-{n:03}"), "daily", "sent", 2 + n);
        }
        assert!(
            !db.list_attention_digests("ann", 100)
                .unwrap()
                .iter()
                .any(|batch| batch.subscription_id == "weekly")
        );
        let latest: Vec<(String, DigestState)> = db
            .latest_attention_digests("ann")
            .unwrap()
            .into_iter()
            .map(|batch| (batch.id, batch.state))
            .collect();
        assert_eq!(
            latest,
            [
                ("daily-119".to_owned(), DigestState::Sent),
                ("weekly-failed".to_owned(), DigestState::Failed)
            ]
        );
        assert!(db.latest_attention_digests("bob").unwrap().is_empty());
    }

    #[test]
    fn daily_subscriptions_and_batches_stored_before_schedules_existed_are_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("digests.sqlite");
        let legacy = rusqlite::Connection::open(&path).unwrap();
        for sql in &super::super::MIGRATIONS[..19] {
            legacy.execute_batch(sql).unwrap();
        }
        legacy
            .execute_batch(
                "INSERT INTO attention_subscriptions (id, user_id, name, cadence, time, scope,
                 projects, kinds, enabled, version, created_at, updated_at, next_run_at,
                 next_run_timezone, last_sent_at)
                 VALUES ('s', 'ann', 'Daily', 'daily', '08:00', 'all', '[]', '[\"decision\"]', 1, 3,
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-02T08:00:00Z', 'UTC',
                 '2026-01-01T08:00:00Z');
                 INSERT INTO attention_digests (id, subscription_id, user_id, subscription_version,
                 destination, due_at, state, attempts, items, new_items, created_at, finished_at)
                 VALUES ('d', 's', 'ann', 3, 'ann@example.com', '2026-01-01T08:00:00Z', 'sent', 1,
                 2, 1, '2026-01-01T08:00:00Z', '2026-01-01T08:00:00Z');",
            )
            .unwrap();
        legacy.pragma_update(None, "user_version", 19).unwrap();
        drop(legacy);

        let db = Db::open(&path).unwrap();
        let sub = db.get_attention_subscription("s").unwrap().unwrap();
        assert_eq!(sub.cadence, DigestCadence::Daily);
        assert_eq!((sub.time.as_str(), sub.version), ("08:00", 3));
        assert_eq!((sub.weekday, sub.reminder_days), (None, None));
        // Subscriptions from before destinations existed keep sending email.
        assert_eq!(sub.destination, DigestDestination::Email);
        assert!(sub.next_run_at.is_some() && sub.last_sent_at.is_some());
        let batch = db.get_attention_digest("d").unwrap().unwrap();
        assert_eq!(batch.state, DigestState::Sent);
        assert!(!batch.reminder);
        assert_eq!((batch.items, batch.new_items), (2, 1));
    }

    #[test]
    fn subscriptions_stored_before_only_new_existed_list_everything_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("digests.sqlite");
        let legacy = rusqlite::Connection::open(&path).unwrap();
        for sql in &super::super::MIGRATIONS[..23] {
            legacy.execute_batch(sql).unwrap();
        }
        legacy
            .execute_batch(
                "INSERT INTO attention_subscriptions (id, user_id, name, cadence, time, scope,
                 projects, kinds, enabled, version, created_at, updated_at, reminder_days,
                 destination)
                 VALUES ('s', 'ann', 'Daily', 'daily', '08:00', 'all', '[]', '[\"people\"]', 1, 2,
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 3, 'ntfy');",
            )
            .unwrap();
        legacy.pragma_update(None, "user_version", 23).unwrap();
        drop(legacy);

        let db = Db::open(&path).unwrap();
        let sub = db.get_attention_subscription("s").unwrap().unwrap();
        assert!(!sub.only_new);
        assert_eq!((sub.version, sub.reminder_days), (2, Some(3)));
        assert_eq!(sub.destination, DigestDestination::Ntfy);
    }

    #[test]
    fn a_baseline_is_recorded_with_its_change_and_keeps_earlier_deliveries() {
        let db = Db::open_in_memory().unwrap();
        let now = artidezi_contract::time::Timestamp::now();
        let settings = SubscriptionSettings {
            name: "New".into(),
            destination: DigestDestination::Email,
            cadence: DigestCadence::Daily,
            time: "08:00".into(),
            weekday: None,
            scope: SubscriptionScope::All,
            projects: vec![],
            kinds: vec![AttentionKind::People],
            reminder_days: None,
            only_new: true,
        };
        let item = |subject: &str, revision| DeliveredItem {
            subject: subject.into(),
            episode: 1,
            revision,
        };
        let id = db
            .create_attention_subscription("ann", &settings, (None, None), 20, &[item("a", 1)], now)
            .unwrap()
            .unwrap();
        let sub = db.get_attention_subscription(&id).unwrap().unwrap();
        assert!(sub.only_new);
        // A refused change records nothing.
        let baseline = [item("a", 3), item("b", 2)];
        assert!(
            !db.update_attention_subscription(
                "ann",
                &id,
                7,
                &settings,
                (None, None),
                &baseline,
                now
            )
            .unwrap()
        );
        assert_eq!(db.attention_deliveries(&id).unwrap(), [item("a", 1)]);
        assert!(
            db.update_attention_subscription(
                "ann",
                &id,
                1,
                &settings,
                (None, None),
                &baseline,
                now
            )
            .unwrap()
        );
        let mut recorded = db.attention_deliveries(&id).unwrap();
        recorded.sort_by(|x, y| x.subject.cmp(&y.subject));
        // `a` keeps the revision it was delivered at, so its change still counts.
        assert_eq!(recorded, [item("a", 1), item("b", 2)]);
    }
}
