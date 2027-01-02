// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

use artidezi_contract::common::RepositoryAccess;
use artidezi_contract::time::Timestamp;
use artidezi_contract::{
    Job,
    attempt::{AttemptRecord, AttemptStatus},
};
use artidezi_store::ArtifactStore;
use artidezi_store::model::{Attempt, AttemptState, HoldReason, Task, TaskKind, TaskState};

use crate::{Orchestrator, Result};

impl Orchestrator {
    pub(crate) fn retry_transient_execution(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        reason: &str,
        problems: &[String],
        recorded: bool,
    ) -> Result<bool> {
        let mut superseded = false;
        if let Some(source) = crate::discovery::source_of(task)? {
            let tracked = self.db.get_pull_request_source(&source.tracking_id)?;
            if tracked.paused {
                return Ok(false);
            }
            if tracked.observed_head != source.input.commit.as_str() {
                let error = crate::OrchestratorError::SourceHeadChanged {
                    expected: source.input.commit.clone(),
                    actual: tracked.observed_head.as_str().into(),
                };
                if !self.reschedule_superseded_source(task, attempt, &error)? {
                    return Ok(false);
                }
                superseded = true;
            }
        }
        if !recorded {
            self.db.record_event(
                Some(&task.id),
                Some(&attempt.id),
                "orchestrator",
                "attempt.rejected",
                serde_json::json!({"problems":problems,"transient_failure":reason}),
            )?;
        }
        if !superseded {
            self.db.record_transient_failure(&attempt.id, reason)?;
            self.state_access().recover_expired_at(Timestamp::now())?;
        }
        Ok(true)
    }

    /// A crash between judging a result invalid and acting on it left `task` working with that
    /// result as its latest attempt: act on it as ingestion would have, through the same
    /// [`Self::act_on_rejection`], with the problems and transient classification it stored. Its
    /// `attempt.rejected` event is not recorded twice. Returns whether there was such a rejection;
    /// a transient failure already recorded waits for its replacement attempt instead.
    pub(crate) fn resume_rejection(&mut self, task: &Task, attempt: &Attempt) -> Result<bool> {
        if task.state != TaskState::Working
            || attempt.state != AttemptState::Invalid
            || self.db.transient_failure_recorded(&attempt.id)?
        {
            return Ok(false);
        }
        // A record that cannot be read again is not run again: the result goes to a person.
        let transient = if attempt.result.is_none() {
            self.stored_transient_failure(attempt)
                .unwrap_or_else(|error| {
                    tracing::warn!(attempt = %attempt.id, %error, "rejected record unreadable");
                    None
                })
        } else {
            None
        };
        let recorded = self.db.list_events(&task.id)?.iter().any(|event| {
            event.kind == "attempt.rejected" && event.attempt_id.as_deref() == Some(&attempt.id)
        });
        let message = if attempt.validation_problems == [crate::ingest::UNFINISHED_VALIDATION] {
            crate::ingest::UNFINISHED_REJECTED
        } else {
            crate::ingest::REJECTED
        };
        self.act_on_rejection(
            task,
            attempt,
            &attempt.validation_problems,
            transient,
            message,
            recorded,
        )?;
        Ok(true)
    }

    /// How ingestion classified a judged attempt's transient failure, from its stored record and
    /// problems. A record of another attempt or job is none.
    fn stored_transient_failure(&self, attempt: &Attempt) -> Result<Option<&'static str>> {
        let Some(reference) = &attempt.attempt_record else {
            return Ok(None);
        };
        let record: AttemptRecord = self.artifacts.get_json(reference)?;
        if record.attempt_id.as_str() != attempt.id || record.job != attempt.job {
            return Ok(None);
        }
        let job = self.load_job(attempt)?;
        Ok(transient_failure(
            &self.artifacts,
            &job,
            &record,
            &attempt.validation_problems,
        ))
    }

    /// Adopt transient failures left by an older controller or a restart, and reconcile held
    /// adaptations whose source moved. Explicit source pauses remain barriers.
    ///
    /// With `fixes`, only fix tasks, otherwise every other task. The maintenance pass recovers fix
    /// tasks just before admission, after reconciliation and retirement released the slots they
    /// could: a fix that waits for a free slot gets one before a waiting batch does.
    pub(crate) fn recover_held_execution(&mut self, fixes: bool) -> Result<Vec<String>> {
        let mut errors = Vec::new();
        for task in self.db.list_tasks(Some(TaskState::NeedsHuman))? {
            if (task.kind == TaskKind::Improvement) != fixes {
                continue;
            }
            if let Err(error) = self.recover_held_task(&task) {
                tracing::warn!(task = %task.id, %error, "automatic held-task recovery deferred");
                errors.push(format!("{}: automatic recovery: {error}", task.id));
            }
        }
        Ok(errors)
    }

    fn recover_held_task(&mut self, task: &Task) -> Result<()> {
        // A fix whose forge is another instance stays with its person until it points back.
        if self.fix_instance_changed(task)?.is_some() {
            return Ok(());
        }
        let Some(attempt) = self.db.latest_attempt(&task.id)? else {
            return Ok(());
        };
        let mut source_moved = false;
        if let Some(source) = crate::discovery::source_of(task)? {
            let tracked = self.db.get_pull_request_source(&source.tracking_id)?;
            if tracked.last_task_id.as_deref() != Some(&task.id) || tracked.operator_paused() {
                return Ok(());
            }
            source_moved = tracked.observed_head != source.input.commit.as_str();
            if source_moved
                && tracked.hold.as_ref().is_some_and(|hold| {
                    hold.reason == HoldReason::DeliveryStopped
                        && hold.task_id.as_deref() == Some(&task.id)
                        && hold.message == crate::source_publish::PROPOSAL_CHANGED
                })
            {
                let policy = serde_json::from_str(&task.policy_snapshot)
                    .map_err(|e| crate::OrchestratorError::Invalid(e.to_string()))?;
                if self.recover_merged_source_proposals(task, &policy)? == TaskState::Done {
                    return Ok(());
                }
            }
        }
        // Older releases did not look at what such a run had committed. It stays with a person, as do
        // its proposals when the source moves.
        if attempt.state == AttemptState::Invalid
            && attempt.result.is_none()
            && attempt
                .validation_problems
                .iter()
                .any(|problem| problem.contains("reported unchanged but HEAD moved"))
        {
            return Ok(());
        }
        if attempt.state == AttemptState::Invalid
            && attempt.result.is_none()
            && !self.db.transient_failure_recorded(&attempt.id)?
            && self
                .config
                .worker_pools
                .get(&attempt.worker_pool)
                .is_some_and(|pool| pool.transient_failure_retries > 0)
        {
            let Some(reason) = self.stored_transient_failure(&attempt)? else {
                return Ok(());
            };
            // A fix that gave up its slot runs again only in a free one; each pass looks again
            // right before admission, so it resumes once one frees, ahead of a waiting batch.
            if !self.fix_slot_available(task)? {
                return Ok(());
            }
            if let Some(source) = crate::discovery::source_of(task)? {
                let mut tracked = self.db.get_pull_request_source(&source.tracking_id)?;
                if tracked.observed_head != source.input.commit.as_str() {
                    let error = crate::OrchestratorError::SourceHeadChanged {
                        expected: source.input.commit.clone(),
                        actual: tracked.observed_head.as_str().into(),
                    };
                    self.reschedule_superseded_source(task, &attempt, &error)?;
                    return Ok(());
                }
                tracked.release_hold();
                tracked.status = "Transient model failure; automatic retry scheduled".into();
                self.db.save_pull_request_source(&tracked)?;
            }
            self.db.adopt_transient_failure(&attempt.id, reason)?;
            self.state_access().recover_expired_at(Timestamp::now())?;
        } else if source_moved
            && attempt.state.is_terminal()
            && !self.db.list_merge_requests(&task.id)?.is_empty()
            && !self.retire_superseded_adaptations(task)?
        {
            // The close path may have proved a harmless rebase. Reconciliation verifies the
            // proposals again and restores review instead of revisiting this hold forever.
            let policy = serde_json::from_str(&task.policy_snapshot)
                .map_err(|e| crate::OrchestratorError::Invalid(e.to_string()))?;
            if let Some(source) = crate::discovery::source_of(task)? {
                let tracked = self.db.get_pull_request_source(&source.tracking_id)?;
                if self.equivalent_adaptation_head(task, &tracked.observed_head.as_str().into())? {
                    self.reconcile_source_task(task, &policy)?;
                }
            }
        }
        Ok(())
    }
}

/// Only incomplete execution with a terminal provider failure qualifies. Never retry forged
/// identities, prohibited repository changes, invalid result documents or failed verification.
pub(crate) fn transient_failure(
    store: &ArtifactStore,
    job: &Job,
    record: &AttemptRecord,
    problems: &[String],
) -> Option<&'static str> {
    use artidezi_contract::job::Harness;
    // Claude Code's adapter marks a run that ended in an error result.
    let error_status = match (&job.agent_profile.harness, record.harness.name.as_str()) {
        (Harness::Codex, "codex") => None,
        (Harness::Claude, "claude") => Some(format!(
            "harness did not complete: {:?}",
            AttemptStatus::HarnessError
        )),
        _ => return None,
    };
    if record.result.is_some() || !record.harness.exit_code.is_some_and(|code| code != 0) {
        return None;
    }
    if !problems
        .iter()
        .any(|problem| problem == "no result document")
        || !problems.iter().all(|problem| {
            problem == "no result document"
                || Some(problem) == error_status.as_ref()
                || job
                    .repositories
                    .iter()
                    .filter(|repo| repo.access == RepositoryAccess::ReadWrite)
                    .any(|repo| {
                        problem
                            == &format!("repository {}: reported unchanged but HEAD moved", repo.id)
                    })
        })
    {
        return None;
    }
    let reference = record.harness.stdout.as_ref()?;
    if !record.artifacts.iter().any(|entry| {
        entry.name == "harness-stdout.log"
            && entry.sha256 == reference.sha256
            && entry.size == reference.size
    }) {
        return None;
    }
    let bytes = store.tail(reference, 64 * 1024).ok()?;
    artidezi_contract::transient::failure(&record.harness.name, &bytes)
}
