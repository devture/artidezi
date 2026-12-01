// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
// SPDX-License-Identifier: Apache-2.0

//! Attention observation's inventory of watched repositories, their threads and freshness.

use super::*;
use std::collections::BTreeMap;

/// Closed threads are kept this long, so that a reopening is recognized, then forgotten.
const CLOSED_RETENTION_SECONDS: i64 = 30 * 86_400;

/// One change to a signal's freshness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignalUpdate {
    pub signal: &'static str,
    pub status: SignalStatus,
    pub detail: Option<String>,
    /// The signal was enrolled afresh: its enrollment time becomes this update's.
    pub enrolled: bool,
}

impl SignalUpdate {
    pub fn new(signal: &'static str, status: SignalStatus, detail: Option<String>) -> Self {
        Self {
            signal,
            status,
            detail,
            enrolled: false,
        }
    }

    fn succeeded(&self) -> bool {
        !matches!(
            self.status,
            SignalStatus::Failing | SignalStatus::Unsupported | SignalStatus::NotObserved
        )
    }
}

impl ConnectionDb {
    pub fn list_observed_repositories(&self) -> Result<Vec<ObservedRepository>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT data FROM observed_repositories ORDER BY repository")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    /// Every thread of one repository, or the open threads of every repository.
    pub fn list_observed_threads(&self, repository: Option<&str>) -> Result<Vec<StoredThread>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT data FROM observed_threads
             WHERE (?1 IS NULL AND open = 1) OR repository = ?1 ORDER BY repository, number",
        )?;
        let rows = stmt.query_map([repository], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    /// How many open threads of each repository dropped their replies (`replies_overflow`), so
    /// give no item, keyed by repository. Repositories without any are left out.
    pub fn count_overflowing_threads(&self) -> Result<BTreeMap<String, u64>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT repository, COUNT(*) FROM observed_threads
             WHERE open = 1 AND replies_overflow = 1 GROUP BY repository",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn list_observation_signals(&self) -> Result<Vec<ObservationSignal>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT repository, signal, status, enrolled_at, last_attempt_at, last_success_at,
             detail FROM observation_signals ORDER BY repository, signal",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ObservationSignal {
                repository: row.get(0)?,
                signal: row.get(1)?,
                status: enum_from_str(&row.get::<_, String>(2)?)?,
                enrolled_at: parse_ts(&row.get::<_, String>(3)?)?,
                last_attempt_at: parse_ts(&row.get::<_, String>(4)?)?,
                last_success_at: row
                    .get::<_, Option<String>>(5)?
                    .as_deref()
                    .map(parse_ts)
                    .transpose()?,
                detail: row.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Saves one pass over a repository in one transaction: its record, the threads it changed
    /// and its signals' freshness. Closed threads past their retention are forgotten.
    pub fn save_observation(
        &mut self,
        repository: &ObservedRepository,
        threads: &[StoredThread],
        signals: &[SignalUpdate],
        now: Timestamp,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.prepare_cached(
            "INSERT INTO observed_repositories (repository, data) VALUES (?1, ?2)
             ON CONFLICT (repository) DO UPDATE SET data = excluded.data",
        )?
        .execute(params![repository.key, serde_json::to_string(repository)?])?;
        for thread in threads {
            tx.prepare_cached(
                "INSERT INTO observed_threads (repository, number, open, updated_at, data,
                 replies_overflow) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (repository, number) DO UPDATE SET open = excluded.open,
                 updated_at = excluded.updated_at, data = excluded.data,
                 replies_overflow = excluded.replies_overflow",
            )?
            .execute(params![
                repository.key,
                thread.number as i64,
                thread.open,
                ts(thread.updated_at),
                serde_json::to_string(thread)?,
                thread.replies_overflow
            ])?;
        }
        tx.prepare_cached(
            "DELETE FROM observed_threads WHERE repository = ?1 AND open = 0 AND updated_at < ?2",
        )?
        .execute(params![
            repository.key,
            ts(now - SignedDuration::from_secs(CLOSED_RETENTION_SECONDS))
        ])?;
        for update in signals {
            tx.prepare_cached(
                "INSERT INTO observation_signals (repository, signal, status, enrolled_at,
                 last_attempt_at, last_success_at, detail) VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6)
                 ON CONFLICT (repository, signal) DO UPDATE SET status = excluded.status,
                 enrolled_at = CASE WHEN ?7 THEN excluded.enrolled_at ELSE enrolled_at END,
                 last_attempt_at = excluded.last_attempt_at,
                 last_success_at = COALESCE(excluded.last_success_at, last_success_at),
                 detail = excluded.detail",
            )?
            .execute(params![
                repository.key,
                update.signal,
                enum_to_str(&update.status),
                ts(now),
                update.succeeded().then(|| ts(now)),
                update.detail,
                update.enrolled
            ])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Forgets a repository no project watches any more, so that watching it again enrolls it
    /// afresh instead of reporting everything that happened in between.
    pub fn forget_observed_repository(&mut self, repository: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        for table in [
            "observed_repositories",
            "observed_threads",
            "observation_signals",
        ] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE repository = ?1"),
                [repository],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::parse_rfc3339("2026-01-01T00:00:00Z").unwrap()
            + SignedDuration::from_secs(seconds)
    }

    fn thread(number: u64, open: bool, updated: i64) -> StoredThread {
        StoredThread {
            repository: "forge/org/app".into(),
            number,
            pull_request: false,
            title: "Crash on start".into(),
            author: "ann".into(),
            author_bot: false,
            open,
            merged: false,
            draft: false,
            target_branch: None,
            target_read_at: None,
            created_at: at(0),
            updated_at: at(updated),
            closed_at: None,
            comments: 0,
            baseline: false,
            history_known: true,
            reopened_at: None,
            ready_at: None,
            activity: vec![],
            replies_overflow: false,
            reviews_read_at: None,
            reviews_due: false,
            history_due: false,
            missing_from_full: 0,
            read_failures: Default::default(),
            body: None,
        }
    }

    fn repository() -> ObservedRepository {
        ObservedRepository {
            key: "forge/org/app".into(),
            forge: "forge".into(),
            remote: "org/app".into(),
            enrolled_at: Some(at(0)),
            next_at: at(600),
            threads_watermark: Some(at(5)),
            threads_listed_at: None,
            comments_watermark: None,
            last_full_at: Some(at(0)),
            renovate_checked_at: None,
            renovate: RenovateHealth::default(),
            unlisted_comments: Default::default(),
            people_enrolled_at: Some(at(0)),
        }
    }

    #[test]
    fn passes_save_threads_and_freshness_and_forget_whole_repositories() {
        let mut db = ConnectionDb::open_in_memory().unwrap();
        let repo = repository();
        let failing = SignalUpdate::new("threads", SignalStatus::Failing, Some("HTTP 500".into()));
        db.save_observation(
            &repo,
            &[thread(1, true, 5), thread(2, false, 5)],
            &[failing],
            at(10),
        )
        .unwrap();
        assert_eq!(db.list_observed_repositories().unwrap(), vec![repo.clone()]);
        assert_eq!(
            db.list_observed_threads(None).unwrap().len(),
            1,
            "open only"
        );
        assert_eq!(db.list_observed_threads(Some(&repo.key)).unwrap().len(), 2);
        let signal = &db.list_observation_signals().unwrap()[0];
        assert_eq!(signal.status, SignalStatus::Failing);
        assert_eq!(signal.last_success_at, None);
        assert_eq!(signal.enrolled_at, at(10));

        // A success keeps the enrollment and records when it last worked; a later failure keeps it.
        let current = SignalUpdate::new("threads", SignalStatus::Current, None);
        db.save_observation(&repo, &[], &[current], at(20)).unwrap();
        let failing = SignalUpdate::new("threads", SignalStatus::Failing, Some("down".into()));
        db.save_observation(&repo, &[], &[failing], at(30)).unwrap();
        let signal = &db.list_observation_signals().unwrap()[0];
        assert_eq!(
            (
                signal.enrolled_at,
                signal.last_success_at,
                signal.last_attempt_at
            ),
            (at(10), Some(at(20)), at(30))
        );

        // A signal nobody asks for is not a success; enrolling it afresh restarts its enrollment.
        let off = SignalUpdate::new("threads", SignalStatus::NotObserved, None);
        db.save_observation(&repo, &[], &[off], at(40)).unwrap();
        let signal = &db.list_observation_signals().unwrap()[0];
        assert_eq!(
            (signal.status, signal.enrolled_at, signal.last_success_at),
            (SignalStatus::NotObserved, at(10), Some(at(20)))
        );
        let afresh = SignalUpdate {
            enrolled: true,
            ..SignalUpdate::new("threads", SignalStatus::CatchingUp, None)
        };
        db.save_observation(&repo, &[], &[afresh], at(50)).unwrap();
        let signal = &db.list_observation_signals().unwrap()[0];
        assert_eq!(
            (signal.enrolled_at, signal.last_success_at),
            (at(50), Some(at(50)))
        );

        // Closed threads are forgotten after 30 days; open ones are kept however old.
        db.save_observation(&repo, &[], &[], at(5 + 30 * 86_400 + 1))
            .unwrap();
        let left: Vec<u64> = db
            .list_observed_threads(Some(&repo.key))
            .unwrap()
            .iter()
            .map(|t| t.number)
            .collect();
        assert_eq!(left, vec![1]);

        db.forget_observed_repository(&repo.key).unwrap();
        assert!(db.list_observed_repositories().unwrap().is_empty());
        assert!(
            db.list_observed_threads(Some(&repo.key))
                .unwrap()
                .is_empty()
        );
        assert!(db.list_observation_signals().unwrap().is_empty());
    }

    fn reply(id: u64, login: &str, seconds: i64) -> ThreadActivity {
        ThreadActivity {
            id,
            review: false,
            at: at(seconds),
            login: login.into(),
            changes_requested: false,
        }
    }

    #[test]
    fn threads_keep_every_reply_once() {
        let mut thread = thread(1, true, 0);
        // Replies by turns, read newest first in one listing: all kept, in time order.
        thread.record_all((0..300).map(|n| {
            let login = if n % 2 == 0 { "bob" } else { "ann" };
            reply(n, login, 1_000 - n as i64)
        }));
        assert_eq!(thread.activity.len(), 300);
        assert!(thread.activity.windows(2).all(|w| w[0].at <= w[1].at));
        // Read again, they change nothing.
        let before = thread.clone();
        thread.record_all((0..300).rev().map(|n| {
            let login = if n % 2 == 0 { "bob" } else { "ann" };
            reply(n, login, 1_000 - n as i64)
        }));
        assert_eq!(thread, before);
        let stored: StoredThread =
            serde_json::from_str(&serde_json::to_string(&thread).unwrap()).unwrap();
        assert_eq!(stored, thread);
        // An edited comment replaces its earlier copy; a review with the same ID is another reply.
        thread.record(reply(0, "bob", 1_001));
        thread.record(ThreadActivity {
            review: true,
            changes_requested: true,
            ..reply(0, "ann", 1_002)
        });
        assert_eq!(thread.activity.iter().filter(|a| a.id == 0).count(), 2);
        assert_eq!(thread.activity.len(), 301);
    }

    #[test]
    fn threads_with_more_replies_than_kept_drop_them() {
        let mut thread = thread(1, true, 0);
        thread.pull_request = true;
        thread.record_all((0..StoredThread::REPLY_LIMIT as u64).map(|n| reply(n, "ann", n as i64)));
        assert!(!thread.replies_overflow);
        thread.replace_reviews([ThreadActivity {
            review: true,
            ..reply(1, "bob", 5)
        }]);
        assert!(thread.replies_overflow);
        assert!(thread.activity.is_empty());
        let stored: StoredThread =
            serde_json::from_str(&serde_json::to_string(&thread).unwrap()).unwrap();
        assert_eq!(stored, thread);
    }

    #[test]
    fn open_threads_that_dropped_their_replies_are_counted_per_repository() {
        let mut db = ConnectionDb::open_in_memory().unwrap();
        let repo = repository();
        let overflowing = |number, open| StoredThread {
            replies_overflow: true,
            ..thread(number, open, 5)
        };
        db.save_observation(
            &repo,
            &[
                overflowing(1, true),
                overflowing(2, true),
                overflowing(3, false),
                thread(4, true, 5),
            ],
            &[],
            at(10),
        )
        .unwrap();
        let other = ObservedRepository {
            key: "forge/org/lib".into(),
            remote: "org/lib".into(),
            ..repository()
        };
        db.save_observation(&other, &[thread(1, true, 5)], &[], at(10))
            .unwrap();
        assert_eq!(
            db.count_overflowing_threads().unwrap(),
            BTreeMap::from([("forge/org/app".to_owned(), 2)])
        );
    }

    #[test]
    fn threads_that_dropped_their_replies_before_the_flag_column_are_still_counted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("observation.sqlite");
        let legacy = rusqlite::Connection::open(&path).unwrap();
        for sql in &super::super::MIGRATIONS[..21] {
            legacy.execute_batch(sql).unwrap();
        }
        let insert = |thread: &StoredThread| {
            legacy
                .execute(
                    "INSERT INTO observed_threads (repository, number, open, updated_at, data)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        thread.repository,
                        thread.number as i64,
                        thread.open,
                        ts(thread.updated_at),
                        serde_json::to_string(thread).unwrap()
                    ],
                )
                .unwrap();
        };
        insert(&StoredThread {
            replies_overflow: true,
            ..thread(1, true, 5)
        });
        insert(&thread(2, true, 5));
        legacy.pragma_update(None, "user_version", 21).unwrap();
        drop(legacy);

        let db = crate::Db::open(&path).unwrap();
        assert_eq!(
            db.count_overflowing_threads().unwrap(),
            BTreeMap::from([("forge/org/app".to_owned(), 1)])
        );
    }
}
