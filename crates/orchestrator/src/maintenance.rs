// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Periodic and human-driven housekeeping that does not belong to a single request.

use artidezi_contract::time::{SignedDuration, Timestamp};
use artidezi_store::model::*;

use crate::{Orchestrator, Result};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TickReport {
    pub lost_attempts: Vec<String>,
    pub reconciled: Vec<(String, TaskState)>,
    pub errors: Vec<String>,
    pub discovered: Vec<String>,
    pub artifact_cleanup: Option<artidezi_store::retention::CleanupReport>,
}

/// Far longer than repacking a large repository takes, but short of a worker's upload timeout.
const COMPACTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// The directories in `dir`, sorted. A missing `dir` has none.
fn subdirectories(dir: &std::path::Path, errors: &mut Vec<String>) -> Vec<std::path::PathBuf> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return vec![],
        Err(error) => {
            errors.push(format!("cache compaction: {}: {error}", dir.display()));
            return vec![];
        }
    };
    let mut dirs = vec![];
    for entry in entries {
        match entry.and_then(|entry| Ok((entry.file_type()?, entry.path()))) {
            Ok((kind, path)) if kind.is_dir() => dirs.push(path),
            Ok(_) => {}
            Err(error) => errors.push(format!("cache compaction: {}: {error}", dir.display())),
        }
    }
    dirs.sort();
    dirs
}

impl Orchestrator {
    /// One maintenance pass: expire dead leases, resume due CI waits and reconcile proposals.
    pub fn tick(&mut self) -> Result<TickReport> {
        self.tick_at(Timestamp::now())
    }

    /// Ingest finishes within one exclusive call, so an attempt still uploaded here means a
    /// crash or panic during validation. Without this, its task would stay active forever.
    fn reject_unfinished_validations(&mut self) -> Result<()> {
        for attempt in self.db.attempts_in_state(AttemptState::Uploaded)? {
            let problems = vec![crate::ingest::UNFINISHED_VALIDATION.to_owned()];
            self.db
                .judge_attempt(&attempt.id, problems.clone(), false)?;
            let task = self.db.get_task(&attempt.task_id)?;
            self.act_on_rejection(
                &task,
                &attempt,
                &problems,
                None,
                crate::ingest::UNFINISHED_REJECTED,
                false,
            )?;
        }
        Ok(())
    }

    pub fn tick_at(&mut self, now: Timestamp) -> Result<TickReport> {
        let mut report = TickReport::default();
        // First, so that a failure elsewhere in the tick never leaves the backup copy stale.
        if self.last_snapshot.is_none_or(|last| {
            let age = now.duration_since(last).as_secs();
            !(0..crate::SNAPSHOT_INTERVAL_SECONDS).contains(&age)
        }) {
            self.snapshot_database(now, &mut report);
        }
        report.lost_attempts = self.state_access().recover_expired_at(now)?;
        self.reject_unfinished_validations()?;
        // Only records what assessments found, so neither the pause nor a forge backoff holds it.
        match self.process_improvement_findings_at(now) {
            Ok(errors) => report.errors.extend(errors),
            Err(error) => report.errors.push(format!("improvement findings: {error}")),
        }
        // Also while discovery is paused: manual publication and worker results still use caches.
        report.errors.extend(self.compact_caches(now));
        // Before the pause check: pausing automatic work does not silence attention. Observation
        // reads the forge first, so the projection sees what it found.
        match self.observe_repositories_at(now) {
            Ok(errors) => report.errors.extend(errors),
            Err(error) => report.errors.push(format!("observation: {error}")),
        }
        if let Err(error) = self.project_attention_at(now) {
            report.errors.push(format!("attention: {error}"));
        }
        if self.db.discovery_paused()? {
            return Ok(report);
        }
        // First, so that one pass never retries its own failure and a forge answer to other work
        // cannot put waiting deliveries off.
        let holds = self.process_holds(now)?;
        report.reconciled.extend(holds.moved);
        report.errors.extend(holds.errors);
        // Indexed queue, independent of task state. Do this before reconciliation so a new inline
        // failure cannot be retried again in the same pass (including ticks with an injected time).
        for mr in self.db.due_branch_cleanups(now, 16)? {
            let task = self.db.get_task(&mr.task_id)?;
            match serde_json::from_str(&task.policy_snapshot) {
                Ok(policy) => self.cleanup_proposal_branch(&task, None, &policy, &mr, now),
                Err(error) => {
                    self.db.record_event(Some(&task.id), None, "orchestrator",
                        "merge_request.branch_delete_failed", serde_json::json!({
                            "repository": mr.repository_id, "number": mr.number,
                            "branch": mr.source_branch, "head": mr.head_commit, "reason": error.to_string()
                        }))?;
                    self.db.finish_branch_cleanup(&mr)?;
                }
            }
        }
        report.errors.extend(self.recover_held_execution(false)?);
        if let Some(policy) = &self.config.instance.artifact_retention
            && now.duration_since(self.last_artifact_cleanup).as_secs()
                >= i64::from(policy.cleanup_interval_seconds)
        {
            self.last_artifact_cleanup = now;
            match self.cleanup_artifacts_at(now, true) {
                Ok(cleanup) => {
                    // A copy that still references deleted files would block later cleanups.
                    if cleanup.removed_bytes > 0
                        || cleanup.expired_bundle_files > 0
                        || cleanup.orphan_files > 0
                    {
                        self.snapshot_database(now, &mut report);
                    }
                    report.artifact_cleanup = Some(cleanup);
                }
                Err(error) => report.errors.push(format!("artifact cleanup: {error}")),
            }
        }
        for task in self.db.list_tasks(Some(TaskState::WaitingForCi))? {
            match self.resume_source_ci(&task, now) {
                Ok(state) => report.reconciled.push((task.id, state)),
                Err(e) => report.errors.push(format!("{}: {e}", task.id)),
            }
        }
        for task in self.db.list_tasks(Some(TaskState::AwaitingReview))? {
            match self.reconcile_task(&task.id) {
                Ok(state) => report.reconciled.push((task.id, state)),
                Err(e) => report.errors.push(format!("{}: {e}", task.id)),
            }
        }
        report.errors.extend(self.retire_ended_fixes());
        report.errors.extend(self.observe_retired_fix_prs());
        // After the slots that reconciliation and retirement released, before admission fills them.
        report.errors.extend(self.recover_held_execution(true)?);
        // Fix tasks are queued like other work; they do not count against discovery's capacity.
        let (admitted, errors) = self.admit_fix_tasks_at(now);
        report.discovered.extend(admitted);
        report.errors.extend(errors);
        let discovery = self.scan_pull_requests_at(None, false, now)?;
        let follow_up = self.follow_up_pull_requests_at(now)?;
        self.persist_forge_backoffs()?;
        report.discovered.extend(discovery.queued);
        report.discovered.extend(follow_up.queued);
        report.errors.extend(discovery.errors);
        report.errors.extend(follow_up.errors);
        // Improvement issues are reported by their own job, outside this exclusive operation:
        // see `ImprovementReporter`.
        Ok(report)
    }

    /// Repacks at most one cache that many fetches left in many packs, so that a slow repack holds
    /// up other operations for one tick only. Publication reads deep into history, and libgit2
    /// reports objects in packs it has no descriptor left to open as missing. This runs between
    /// operations, and skips the pass while a worker's bundles are being inspected, so that nothing
    /// reads from a pack the repack removes. A cache whose repack failed waits an hour.
    fn compact_caches(&mut self, now: Timestamp) -> Vec<String> {
        let gate = self.cache_gate.clone();
        let _writing = match gate.try_write() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return vec![],
        };
        let mut errors = vec![];
        // `<forge>/<remote>.git`, and the same under `@app-sources`; see `open_cache`.
        let mut caches = vec![];
        for root in [
            self.caches_root.clone(),
            self.caches_root.join("@app-sources"),
        ] {
            for forge in subdirectories(&root, &mut errors) {
                if forge.file_name().is_some_and(|name| name == "@app-sources") {
                    continue;
                }
                caches.extend(
                    subdirectories(&forge, &mut errors)
                        .into_iter()
                        .filter(|path| path.extension().is_some_and(|ext| ext == "git")),
                );
            }
        }
        self.compaction_retries
            .retain(|path, retry| caches.contains(path) && *retry > now);
        for path in caches {
            if self.compaction_retries.contains_key(&path) {
                continue;
            }
            match artidezi_git::cache::compact(&path, Some(COMPACTION_TIMEOUT)) {
                Ok(false) => continue,
                Ok(true) => break,
                Err(error) => {
                    errors.push(format!("cache compaction: {}: {error}", path.display()));
                    self.compaction_retries
                        .insert(path, now + SignedDuration::from_hours(1));
                    break;
                }
            }
        }
        errors
    }

    fn snapshot_database(&mut self, now: Timestamp, report: &mut TickReport) {
        self.last_snapshot = Some(now);
        if let Err(error) = self.db.snapshot_to(&self.snapshot_path) {
            report.errors.push(format!("database snapshot: {error}"));
        }
    }

    pub fn cleanup_artifacts_at(
        &mut self,
        now: Timestamp,
        apply: bool,
    ) -> Result<artidezi_store::retention::CleanupReport> {
        let policy = self
            .config
            .instance
            .artifact_retention
            .clone()
            .ok_or_else(|| {
                crate::OrchestratorError::Invalid(
                    "instance.artifact_retention is not configured".into(),
                )
            })?;
        let mut refresh_errors = Vec::new();
        let cutoff = now
            - SignedDuration::from_secs(i64::from(policy.completed_task_bundle_retention_seconds));
        for task in self.db.list_tasks(None)? {
            if !task.state.is_terminal()
                || (task.updated_at > cutoff && !self.db.task_inputs_expired(&task.id)?)
            {
                continue;
            }
            // A fix PR's terminal state has outcomes of its own, which the maintenance pass
            // records when it observes the PRs of ended fix tasks.
            if task.kind == TaskKind::Improvement {
                continue;
            }
            for mr in self.db.list_merge_requests(&task.id)? {
                if mr.state != MergeRequestState::Open {
                    continue;
                }
                if let Err(error) = self.refresh_retired_publication(&task, mr, now) {
                    refresh_errors.push(format!("{}: {error}", task.id));
                }
            }
        }
        self.persist_forge_backoffs()?;
        let mut report =
            artidezi_store::retention::cleanup(&mut self.db, &self.artifacts, &policy, now, apply)?;
        report.publication_refresh_errors = refresh_errors;
        Ok(report)
    }

    /// Observes retired proposals without invoking delivery, automerge, tagging or task transitions.
    fn refresh_retired_publication(
        &mut self,
        task: &Task,
        mut mr: PublishedMergeRequest,
        now: Timestamp,
    ) -> Result<()> {
        let policy: artidezi_config::ResolvedProjectPolicy =
            serde_json::from_str(&task.policy_snapshot)
                .map_err(|e| crate::OrchestratorError::Invalid(e.to_string()))?;
        let repository = policy
            .repositories
            .get(mr.repository_id.as_str())
            .ok_or_else(|| {
                crate::OrchestratorError::Invalid(
                    "published repository is absent from frozen policy".into(),
                )
            })?;
        if repository.forge != mr.forge
            || repository.forge_api_base_url.as_ref().is_some_and(|url| {
                self.config.forges.get(&mr.forge).is_none_or(|forge| {
                    !artidezi_config::model::same_api_base_url(&forge.api_base_url, url)
                })
            })
        {
            return Err(crate::OrchestratorError::Invalid(
                "published forge identity changed".into(),
            ));
        }
        let info = self
            .forge(&mr.forge)?
            .get_merge_request(&repository.remote, mr.number)?;
        mr.state = match info.state {
            artidezi_forge::MergeRequestState::Open => return Ok(()),
            artidezi_forge::MergeRequestState::Closed => MergeRequestState::Closed,
            artidezi_forge::MergeRequestState::Merged => MergeRequestState::Merged,
        };
        mr.updated_at = now;
        self.db.upsert_merge_request(&mr)?;
        if mr.state == MergeRequestState::Merged {
            self.cleanup_proposal_branch(task, None, &policy, &mr, now);
        }
        self.db.record_event(Some(&task.id), None, "orchestrator", "publication.retired_state_observed", serde_json::json!({"repository": mr.repository_id, "number": mr.number, "state": mr.state}))?;
        Ok(())
    }

    /// A human closes a task without delivery. Any running attempt is cancelled.
    pub fn close_task(&mut self, task_id: &str, actor: &str) -> Result<Task> {
        let task = self.db.get_task(task_id)?;
        self.pause_task_source(&task, HoldReason::OperatorPause, "Paused by a human")?;
        if let Some(latest) = self.db.latest_attempt(task_id)?
            && !latest.state.is_terminal()
        {
            self.db.cancel_attempt(&latest.id, actor)?;
        }
        self.db.set_task_state(task_id, TaskState::Closed, actor)?;
        Ok(self.db.get_task(task_id)?)
    }
}
