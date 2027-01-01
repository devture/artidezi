// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

use artidezi_contract::time::{SignedDuration, Timestamp};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use artidezi_contract::common::{ArtifactRef, Outcome};

use crate::Result;
use crate::model::*;

mod connection;
use connection::ConnectionDb;
pub use connection::digests::{DigestClaim, DigestSnapshot, NextRun, SubscriptionSnapshot};
pub use connection::observation::SignalUpdate;
pub use connection::sessions::UiSession;
pub use connection::ui_users::{UiAccountDeclaration, UiGrant, UiUser};

/// Cloneable access to the instance's single SQLite connection. Each operation holds the lock
/// only for its SQL queries/transaction; callers never hold it over Git, forge or artifact I/O.
/// The private implementation can call its own helpers without recursively acquiring this lock.
#[derive(Clone)]
pub struct Db {
    inner: Arc<Mutex<ConnectionDb>>,
}

impl Db {
    pub fn adopt_transient_failure(&mut self, attempt_id: &str, reason: &str) -> Result<bool> {
        self.connection()
            .adopt_transient_failure(attempt_id, reason)
    }
    pub fn transient_failure_recorded(&self, attempt_id: &str) -> Result<bool> {
        self.connection().transient_failure_recorded(attempt_id)
    }
    pub fn discovery_paused(&self) -> Result<bool> {
        self.connection().discovery_paused()
    }
    pub fn set_discovery_paused(&mut self, paused: bool, actor: &str) -> Result<()> {
        self.connection().set_discovery_paused(paused, actor)
    }
    pub fn record_transient_failure(&self, attempt_id: &str, reason: &str) -> Result<()> {
        self.connection()
            .record_transient_failure(attempt_id, reason)
    }
    pub fn pending_transient_failures(&self) -> Result<Vec<Attempt>> {
        self.connection().pending_transient_failures()
    }
    pub fn recover_transient_attempt(
        &mut self,
        failed: &str,
        replacement: &Attempt,
        max_retries: u32,
        now: Timestamp,
    ) -> Result<bool> {
        self.connection()
            .recover_transient_attempt(failed, replacement, max_retries, now)
    }
    pub fn observe_worker(
        &self,
        pool: &str,
        id: &str,
        quarantined: Option<bool>,
        waiting_for_disk: Option<bool>,
        now: Timestamp,
    ) -> Result<()> {
        self.connection()
            .observe_worker(pool, id, quarantined, waiting_for_disk, now)
    }

    pub fn record_worker_offer(
        &self,
        pool: &str,
        id: &str,
        harnesses: &[artidezi_contract::wire::AdvertisedHarness],
        tags: &[String],
        now: Timestamp,
    ) -> Result<()> {
        self.connection()
            .record_worker_offer(pool, id, harnesses, tags, now)
    }
    pub fn forget_unlisted_workers(&self, listed: &[(&str, &str)]) -> Result<()> {
        self.connection().forget_unlisted_workers(listed)
    }

    pub fn list_workers(&self) -> Result<Vec<Worker>> {
        self.connection().list_workers()
    }

    pub fn drain_worker(&mut self, pool: &str, id: &str, drained: bool, actor: &str) -> Result<()> {
        self.connection().drain_worker(pool, id, drained, actor)
    }

    pub fn pending_lost_attempts(&self) -> Result<Vec<Attempt>> {
        self.connection().pending_lost_attempts()
    }

    pub fn recover_lost_attempt(
        &mut self,
        lost: &str,
        replacement: Option<&Attempt>,
        max_retries: u32,
    ) -> Result<bool> {
        self.connection()
            .recover_lost_attempt(lost, replacement, max_retries)
    }
    pub fn task_inputs_expired(&self, task_id: &str) -> Result<bool> {
        self.connection().task_inputs_expired(task_id)
    }

    pub fn expire_task_inputs(&self, task_id: &str, now: Timestamp) -> Result<()> {
        self.connection().expire_task_inputs(task_id, now)
    }
    pub fn receive_improvement_document(
        &self,
        attempt_id: &str,
        task_id: &str,
        document: &ArtifactRef,
        worker_id: &str,
        now: Timestamp,
    ) -> Result<bool> {
        self.connection()
            .receive_improvement_document(attempt_id, task_id, document, worker_id, now)
    }

    pub fn improvement_issue_snapshot(
        &self,
        forge: &str,
        remote: &str,
        label: &str,
    ) -> Result<Option<ImprovementIssueSnapshot>> {
        self.connection()
            .improvement_issue_snapshot(forge, remote, label)
    }

    pub fn store_improvement_issue_snapshot(
        &self,
        snapshot: &ImprovementIssueSnapshot,
    ) -> Result<()> {
        self.connection().store_improvement_issue_snapshot(snapshot)
    }

    pub fn fixed_improvement_issues(
        &self,
        forge: &str,
        remote: &str,
    ) -> Result<Vec<ImprovementIssue>> {
        self.connection().fixed_improvement_issues(forge, remote)
    }

    pub fn forget_improvement_issue_snapshot(
        &self,
        forge: &str,
        remote: &str,
        label: &str,
    ) -> Result<()> {
        self.connection()
            .forget_improvement_issue_snapshot(forge, remote, label)
    }

    pub fn request_improvement_issue_snapshot_refresh(
        &self,
        forge: &str,
        remote: &str,
    ) -> Result<()> {
        self.connection()
            .request_improvement_issue_snapshot_refresh(forge, remote)
    }

    pub fn retain_improvement_issue_snapshots(
        &self,
        keep: &[(String, String, String)],
    ) -> Result<()> {
        self.connection().retain_improvement_issue_snapshots(keep)
    }

    pub fn improvement_findings(&self, attempt_id: &str) -> Result<Option<ImprovementFindings>> {
        self.connection().improvement_findings(attempt_id)
    }

    pub fn pending_improvement_findings(&self, limit: u32) -> Result<Vec<ImprovementFindings>> {
        self.connection().pending_improvement_findings(limit)
    }

    pub fn settle_improvement_findings(
        &self,
        attempt_id: &str,
        settlement: &FindingsSettlement,
        now: Timestamp,
    ) -> Result<bool> {
        self.connection()
            .settle_improvement_findings(attempt_id, settlement, now)
    }

    pub fn task_improvement_findings(&self, task_id: &str) -> Result<Vec<ImprovementFindings>> {
        self.connection().task_improvement_findings(task_id)
    }

    pub fn troubled_improvement_findings(
        &self,
        since: Timestamp,
    ) -> Result<Vec<ImprovementFindings>> {
        self.connection().troubled_improvement_findings(since)
    }

    pub fn improvement_issue_numbers(&self) -> Result<Vec<ImprovementIssueNumber>> {
        self.connection().improvement_issue_numbers()
    }

    pub fn list_improvement_issues(&self, task_id: &str) -> Result<Vec<ImprovementIssue>> {
        self.connection().list_improvement_issues(task_id)
    }

    pub fn all_improvement_issues(&self) -> Result<Vec<ImprovementIssue>> {
        self.connection().all_improvement_issues()
    }

    pub fn open_improvement_issue_counts(&self) -> Result<std::collections::BTreeMap<String, u64>> {
        self.connection().open_improvement_issue_counts()
    }

    pub fn get_improvement_issue(&self, finding_id: &str) -> Result<Option<ImprovementIssue>> {
        self.connection().get_improvement_issue(finding_id)
    }

    pub fn reportable_improvement_attempts(&self, now: Timestamp) -> Result<Vec<String>> {
        self.connection().reportable_improvement_attempts(now)
    }

    pub fn reportable_improvement_issues_of(
        &self,
        attempt_id: &str,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<ImprovementIssue>> {
        self.connection()
            .reportable_improvement_issues_of(attempt_id, now, limit)
    }

    pub fn unsettled_fix_tasks(&self) -> Result<Vec<String>> {
        self.connection().unsettled_fix_tasks()
    }

    pub fn settle_fix_gate(
        &self,
        task_id: &str,
        gate: FixGate,
        payload: serde_json::Value,
        now: Timestamp,
    ) -> Result<usize> {
        self.connection()
            .settle_fix_gate(task_id, gate, payload, now)
    }

    pub fn fix_slots_taken(&self, project: &str) -> Result<u32> {
        self.connection().fix_slots_taken(project)
    }

    pub fn fix_task_holds_slot(&self, fix_task_id: &str) -> Result<bool> {
        self.connection().fix_task_holds_slot(fix_task_id)
    }

    pub fn fix_slot_holders(&self, project: &str) -> Result<Vec<ImprovementIssue>> {
        self.connection().fix_slot_holders(project)
    }

    pub fn waiting_fix_rows(&self, project: &str) -> Result<Vec<ImprovementIssue>> {
        self.connection().waiting_fix_rows(project)
    }

    pub fn admit_fix_batch(&self, batch: &[(String, Task, Attempt, Timestamp)]) -> Result<bool> {
        self.connection().admit_fix_batch(batch)
    }

    pub fn store_fix_context(
        &self,
        finding_id: &str,
        context: &FixContext,
        read_at: Timestamp,
    ) -> Result<bool> {
        self.connection()
            .store_fix_context(finding_id, context, read_at)
    }

    pub fn fix_context(&self, finding_id: &str) -> Result<Option<(FixContext, Timestamp)>> {
        self.connection().fix_context(finding_id)
    }

    pub fn store_fix_confirmation(
        &self,
        finding_id: &str,
        confirmation: &FixConfirmation,
        read_at: Timestamp,
    ) -> Result<bool> {
        self.connection()
            .store_fix_confirmation(finding_id, confirmation, read_at)
    }

    pub fn fix_confirmation(
        &self,
        finding_id: &str,
    ) -> Result<Option<(FixConfirmation, Timestamp)>> {
        self.connection().fix_confirmation(finding_id)
    }

    pub fn record_fix_confirmation_failure(
        &self,
        finding_id: &str,
        attempt: &FixConfirmationAttempt,
    ) -> Result<bool> {
        self.connection()
            .record_fix_confirmation_failure(finding_id, attempt)
    }

    pub fn fix_confirmation_attempt(
        &self,
        finding_id: &str,
    ) -> Result<Option<FixConfirmationAttempt>> {
        self.connection().fix_confirmation_attempt(finding_id)
    }

    pub fn fix_row_of(&self, fix_task_id: &str) -> Result<Option<ImprovementIssue>> {
        self.connection().fix_row_of(fix_task_id)
    }

    pub fn change_fix_row(
        &self,
        finding_id: &str,
        fix_task_id: Option<&str>,
        change: &FixRowChange,
        now: Timestamp,
    ) -> Result<bool> {
        self.connection()
            .change_fix_row(finding_id, fix_task_id, change, now)
    }

    pub fn record_fix_pr_outcome(&self, outcome: &FixPrOutcome) -> Result<()> {
        self.connection().record_fix_pr_outcome(outcome)
    }

    pub fn retry_fix(&self, finding_id: &str, actor: &str, now: Timestamp) -> Result<bool> {
        self.connection().retry_fix(finding_id, actor, now)
    }

    pub fn issue_closes_due(&self, now: Timestamp, limit: u32) -> Result<Vec<ImprovementIssue>> {
        self.connection().issue_closes_due(now, limit)
    }

    pub fn open_improvement_issues(&self) -> Result<Vec<ImprovementIssue>> {
        self.connection().open_improvement_issues()
    }

    pub fn observe_improvement_issue(
        &self,
        finding_id: &str,
        observation: Option<&str>,
        now: Timestamp,
    ) -> Result<()> {
        self.connection()
            .observe_improvement_issue(finding_id, observation, now)
    }

    pub fn leave_improvement_issue(
        &self,
        finding_id: &str,
        state: ImprovementIssueState,
        observation: &str,
        defer_until: Option<Timestamp>,
        now: Timestamp,
    ) -> Result<bool> {
        self.connection()
            .leave_improvement_issue(finding_id, state, observation, defer_until, now)
    }

    pub fn improvement_issues_with_fixes(&self) -> Result<Vec<ImprovementIssue>> {
        self.connection().improvement_issues_with_fixes()
    }

    pub fn change_improvement_issue(
        &self,
        finding_id: &str,
        from: ImprovementIssueState,
        change: &ImprovementIssueChange,
        now: Timestamp,
    ) -> Result<bool> {
        self.connection()
            .change_improvement_issue(finding_id, from, change, now)
    }

    pub fn retention_metadata(&self) -> Result<Vec<serde_json::Value>> {
        self.connection().retention_metadata()
    }

    pub fn pin_artifact_upload(
        &self,
        attempt_id: &str,
        artifact: &ArtifactRef,
        now: Timestamp,
    ) -> Result<()> {
        self.connection()
            .pin_artifact_upload(attempt_id, artifact, now)
    }

    pub fn pin_artifact_upload_within(
        &self,
        attempt_id: &str,
        artifact: &ArtifactRef,
        max_bytes: u64,
        now: Timestamp,
    ) -> Result<bool> {
        self.connection()
            .pin_artifact_upload_within(attempt_id, artifact, max_bytes, now)
    }

    pub fn artifact_uploads(&self) -> Result<Vec<(String, ArtifactRef, Timestamp)>> {
        self.connection().artifact_uploads()
    }

    pub fn artifact_was_deleted(&self, sha256: &str) -> Result<bool> {
        self.connection().artifact_was_deleted(sha256)
    }

    pub fn record_artifact_deletion(
        &self,
        artifact: &ArtifactRef,
        now: Timestamp,
        reason: &str,
    ) -> Result<()> {
        self.connection()
            .record_artifact_deletion(artifact, now, reason)
    }

    /// Writes a consistent copy of the database to `dest`, replacing it atomically, so that a file
    /// backup taken while the orchestrator runs always contains one intact database. Other database
    /// calls wait while the copy is written.
    pub fn snapshot_to(&self, dest: &Path) -> Result<()> {
        self.connection().snapshot_to(dest)
    }

    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            inner: Arc::new(Mutex::new(ConnectionDb::open(path)?)),
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        Ok(Self {
            inner: Arc::new(Mutex::new(ConnectionDb::open_in_memory()?)),
        })
    }

    fn connection(&self) -> MutexGuard<'_, ConnectionDb> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn list_pull_request_sources(
        &self,
        project: Option<&str>,
    ) -> Result<Vec<TrackedPullRequest>> {
        self.connection().list_pull_request_sources(project)
    }

    pub fn open_dry_run_sources(&self) -> Result<Vec<TrackedPullRequest>> {
        self.connection().open_dry_run_sources()
    }

    pub fn get_pull_request_source(&self, id: &str) -> Result<TrackedPullRequest> {
        self.connection().get_pull_request_source(id)
    }

    pub fn save_pull_request_source(&self, source: &TrackedPullRequest) -> Result<()> {
        self.connection().save_pull_request_source(source)
    }

    pub fn supersede_source_task(
        &mut self,
        task_id: &str,
        attempt_id: &str,
        actor: &str,
        payload: serde_json::Value,
        source: &TrackedPullRequest,
    ) -> Result<()> {
        self.connection()
            .supersede_source_task(task_id, attempt_id, actor, payload, source)
    }

    pub fn insert_discovery_task(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        source: &TrackedPullRequest,
    ) -> Result<()> {
        self.connection()
            .insert_discovery_task(task, attempt, source)
    }

    pub fn defer_forge(&self, forge: &str, retry_after: Timestamp) -> Result<()> {
        self.connection().defer_forge(forge, retry_after)
    }

    pub fn forge_retry_after(&self, forge: &str) -> Result<Option<Timestamp>> {
        self.connection().forge_retry_after(forge)
    }

    pub fn discovery_scan_due(
        &mut self,
        project: &str,
        interval_seconds: u32,
        now: Timestamp,
        force: bool,
    ) -> Result<bool> {
        self.connection()
            .discovery_scan_due(project, interval_seconds, now, force)
    }

    pub fn insert_task(&mut self, task: &Task) -> Result<()> {
        self.connection().insert_task(task)
    }

    pub fn get_task(&self, id: &str) -> Result<Task> {
        self.connection().get_task(id)
    }

    pub fn get_task_by_number(&self, number: i64) -> Result<Task> {
        self.connection().get_task_by_number(number)
    }

    pub fn list_tasks(&self, state: Option<TaskState>) -> Result<Vec<Task>> {
        self.connection().list_tasks(state)
    }

    pub fn list_task_summaries(&self, filter: &TaskFilter) -> Result<Vec<TaskSummary>> {
        self.connection().list_task_summaries(filter)
    }

    pub fn set_task_state(&mut self, id: &str, next: TaskState, actor: &str) -> Result<()> {
        self.connection().set_task_state(id, next, actor)
    }

    pub fn insert_attempt(&mut self, attempt: &Attempt) -> Result<()> {
        self.connection().insert_attempt(attempt)
    }

    pub fn insert_attempt_recording(
        &mut self,
        attempt: &Attempt,
        event: Option<(&str, serde_json::Value)>,
    ) -> Result<()> {
        self.connection().insert_attempt_recording(attempt, event)
    }

    pub fn wait_for_source_ci(&mut self, task_id: &str, next_check_at: Timestamp) -> Result<()> {
        self.connection().wait_for_source_ci(task_id, next_check_at)
    }

    pub fn claim_source_ci_check(
        &mut self,
        task_id: &str,
        now: Timestamp,
        next_check_at: Timestamp,
    ) -> Result<bool> {
        self.connection()
            .claim_source_ci_check(task_id, now, next_check_at)
    }

    pub fn hold_task(&mut self, hold: TaskHold<'_>, actor: &str) -> Result<()> {
        self.connection().hold_task(hold, actor)
    }

    pub fn list_task_holds(&self) -> Result<Vec<(String, Hold)>> {
        self.connection().list_task_holds()
    }

    pub fn get_attempt(&self, id: &str) -> Result<Attempt> {
        self.connection().get_attempt(id)
    }

    pub fn list_attempts(&self, task_id: &str) -> Result<Vec<Attempt>> {
        self.connection().list_attempts(task_id)
    }

    pub fn attempts_in_state(&self, state: AttemptState) -> Result<Vec<Attempt>> {
        self.connection().attempts_in_state(state)
    }

    pub fn latest_attempt(&self, task_id: &str) -> Result<Option<Attempt>> {
        self.connection().latest_attempt(task_id)
    }

    /// Like [`Self::lease_next_attempt`], skipping queued attempts that `accepts` declines.
    pub fn lease_next_attempt_matching(
        &mut self,
        worker_pool: &str,
        worker_id: &str,
        ttl: SignedDuration,
        now: Timestamp,
        accepts: impl Fn(&Attempt) -> bool,
    ) -> Result<Option<(Attempt, Lease)>> {
        self.connection()
            .lease_next_attempt_matching(worker_pool, worker_id, ttl, now, accepts)
    }

    pub fn lease_next_attempt(
        &mut self,
        worker_pool: &str,
        worker_id: &str,
        ttl: SignedDuration,
        now: Timestamp,
    ) -> Result<Option<(Attempt, Lease)>> {
        self.connection()
            .lease_next_attempt(worker_pool, worker_id, ttl, now)
    }

    pub fn get_lease(&self, attempt_id: &str) -> Result<Option<Lease>> {
        self.connection().get_lease(attempt_id)
    }

    pub fn heartbeat(
        &mut self,
        attempt_id: &str,
        worker_id: &str,
        ttl: SignedDuration,
        now: Timestamp,
    ) -> Result<Lease> {
        self.connection().heartbeat(attempt_id, worker_id, ttl, now)
    }

    /// Renews a lease without extending it beyond the immutable job's execution deadline.
    pub fn heartbeat_until(
        &mut self,
        attempt_id: &str,
        worker_id: &str,
        ttl: SignedDuration,
        now: Timestamp,
        deadline: Timestamp,
    ) -> Result<Lease> {
        self.connection()
            .heartbeat_until(attempt_id, worker_id, ttl, now, deadline)
    }

    pub fn expire_leases(&mut self, now: Timestamp) -> Result<Vec<String>> {
        self.connection().expire_leases(now)
    }

    pub fn record_upload(
        &mut self,
        attempt_id: &str,
        worker_id: &str,
        record: &ArtifactRef,
        result: Option<&ArtifactRef>,
        outcome: Option<Outcome>,
    ) -> Result<()> {
        self.connection()
            .record_upload(attempt_id, worker_id, record, result, outcome)
    }

    pub fn judge_attempt(
        &mut self,
        attempt_id: &str,
        problems: Vec<String>,
        offers_improvements: bool,
    ) -> Result<AttemptState> {
        self.connection()
            .judge_attempt(attempt_id, problems, offers_improvements)
    }

    pub fn withdraw_queued_source_task(
        &mut self,
        attempt: &Attempt,
        actor: &str,
        source: &TrackedPullRequest,
    ) -> Result<bool> {
        self.connection()
            .withdraw_queued_source_task(attempt, actor, source)
    }

    /// Atomically cancel only queued work. A worker which leased it first may finish.
    pub fn cancel_queued_attempt(&mut self, attempt_id: &str, actor: &str) -> Result<bool> {
        self.connection().cancel_queued_attempt(attempt_id, actor)
    }

    pub fn cancel_attempt(&mut self, attempt_id: &str, actor: &str) -> Result<()> {
        self.connection().cancel_attempt(attempt_id, actor)
    }

    pub fn upsert_merge_request(&mut self, mr: &PublishedMergeRequest) -> Result<()> {
        self.connection().upsert_merge_request(mr)
    }

    pub fn due_branch_cleanups(
        &self,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<PublishedMergeRequest>> {
        self.connection().due_branch_cleanups(now, limit)
    }

    pub fn begin_branch_cleanup(
        &self,
        mr: &PublishedMergeRequest,
        now: Timestamp,
    ) -> Result<Option<(PublishedMergeRequest, u32)>> {
        self.connection().begin_branch_cleanup(mr, now)
    }

    pub fn postpone_branch_cleanup(
        &self,
        mr: &PublishedMergeRequest,
        until: Timestamp,
    ) -> Result<()> {
        self.connection().postpone_branch_cleanup(mr, until)
    }

    pub fn finish_branch_cleanup(&self, mr: &PublishedMergeRequest) -> Result<()> {
        self.connection().finish_branch_cleanup(mr)
    }

    pub fn get_merge_request(
        &self,
        task_id: &str,
        repository_id: &str,
    ) -> Result<Option<PublishedMergeRequest>> {
        self.connection().get_merge_request(task_id, repository_id)
    }

    pub fn list_merge_requests(&self, task_id: &str) -> Result<Vec<PublishedMergeRequest>> {
        self.connection().list_merge_requests(task_id)
    }

    pub fn record_event(
        &self,
        task_id: Option<&str>,
        attempt_id: Option<&str>,
        actor: &str,
        kind: &str,
        payload: serde_json::Value,
    ) -> Result<i64> {
        self.connection()
            .record_event(task_id, attempt_id, actor, kind, payload)
    }

    pub fn list_events(&self, task_id: &str) -> Result<Vec<Event>> {
        self.connection().list_events(task_id)
    }

    pub fn ui_session_csrf(
        &self,
        token_digest: Option<&str>,
        scope: &str,
        now: Timestamp,
    ) -> Result<Option<UiSession>> {
        self.connection().ui_session_csrf(token_digest, scope, now)
    }

    pub fn save_ui_session(
        &mut self,
        token_digest: &str,
        session: &UiSession,
        scope: &str,
        expires_at: Timestamp,
        replaced_digest: Option<&str>,
        now: Timestamp,
    ) -> Result<bool> {
        self.connection().save_ui_session(
            token_digest,
            session,
            scope,
            expires_at,
            replaced_digest,
            now,
        )
    }

    pub fn delete_ui_session(&self, token_digest: &str) -> Result<()> {
        self.connection().delete_ui_session(token_digest)
    }

    pub fn get_ui_user(&self, id: &str) -> Result<Option<UiUser>> {
        self.connection().get_ui_user(id)
    }

    pub fn reconcile_ui_accounts(&mut self, desired: &[UiAccountDeclaration]) -> Result<()> {
        self.connection().reconcile_ui_accounts(desired)
    }

    pub fn list_ui_users(&self) -> Result<Vec<UiUser>> {
        self.connection().list_ui_users()
    }

    pub fn create_ui_user(&self, user: &UiUser) -> Result<()> {
        self.connection().create_ui_user(user)
    }

    pub fn update_ui_user(&mut self, user: &UiUser) -> Result<bool> {
        self.connection().update_ui_user(user)
    }

    pub fn change_ui_password(
        &mut self,
        id: &str,
        expected_hash: &str,
        new_hash: &str,
    ) -> Result<bool> {
        self.connection()
            .change_ui_password(id, expected_hash, new_hash)
    }

    pub fn change_ui_timezone(&mut self, id: &str, timezone: &str) -> Result<bool> {
        self.connection().change_ui_timezone(id, timezone)
    }

    pub fn apply_attention(&self, observed: &[AttentionObservation], now: Timestamp) -> Result<()> {
        self.connection().apply_attention(observed, now)
    }

    pub fn list_attention_items(&self) -> Result<Vec<AttentionItem>> {
        self.connection().list_attention_items()
    }

    pub fn get_attention_item(&self, subject: &str, episode: i64) -> Result<Option<AttentionItem>> {
        self.connection().get_attention_item(subject, episode)
    }

    pub fn snooze_attention(
        &self,
        user_id: &str,
        subject: &str,
        episode: i64,
        revision: i64,
        until: Option<Timestamp>,
        now: Timestamp,
    ) -> Result<bool> {
        self.connection()
            .snooze_attention(user_id, subject, episode, revision, until, now)
    }

    /// Selects and snoozes current items within one transaction.
    /// Returns false if the user is missing or disabled.
    pub fn snooze_attention_bulk(
        &self,
        user_id: &str,
        until: Option<Timestamp>,
        now: Timestamp,
        select: impl FnOnce(UiUser, Vec<AttentionItem>, Vec<AttentionSnooze>) -> Vec<AttentionItem>,
    ) -> Result<bool> {
        self.connection()
            .snooze_attention_bulk(user_id, until, now, select)
    }

    pub fn unsnooze_attention(&self, user_id: &str, subject: &str, episode: i64) -> Result<bool> {
        self.connection()
            .unsnooze_attention(user_id, subject, episode)
    }

    pub fn list_attention_snoozes(&self, user_id: &str) -> Result<Vec<AttentionSnooze>> {
        self.connection().list_attention_snoozes(user_id)
    }

    pub fn task_has_event(&self, task_id: &str, kinds: &[&str]) -> Result<bool> {
        self.connection().task_has_event(task_id, kinds)
    }

    pub fn list_attention_subscriptions(
        &self,
        user_id: Option<&str>,
    ) -> Result<Vec<AttentionSubscription>> {
        self.connection().list_attention_subscriptions(user_id)
    }

    pub fn get_attention_subscription(&self, id: &str) -> Result<Option<AttentionSubscription>> {
        self.connection().get_attention_subscription(id)
    }

    pub fn create_attention_subscription(
        &self,
        user_id: &str,
        settings: &SubscriptionSettings,
        next: NextRun<'_>,
        limit: usize,
        baseline: &[DeliveredItem],
        now: Timestamp,
    ) -> Result<Option<String>> {
        self.connection()
            .create_attention_subscription(user_id, settings, next, limit, baseline, now)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_attention_subscription(
        &self,
        user_id: &str,
        id: &str,
        version: i64,
        settings: &SubscriptionSettings,
        next: NextRun<'_>,
        baseline: &[DeliveredItem],
        now: Timestamp,
    ) -> Result<bool> {
        self.connection()
            .update_attention_subscription(user_id, id, version, settings, next, baseline, now)
    }

    pub fn set_attention_subscription_enabled(
        &self,
        user_id: &str,
        id: &str,
        version: i64,
        enabled: bool,
        next: NextRun<'_>,
        now: Timestamp,
    ) -> Result<bool> {
        self.connection()
            .set_attention_subscription_enabled(user_id, id, version, enabled, next, now)
    }

    pub fn delete_attention_subscription(
        &self,
        user_id: &str,
        id: &str,
        version: i64,
    ) -> Result<bool> {
        self.connection()
            .delete_attention_subscription(user_id, id, version)
    }

    pub fn reschedule_attention_subscription(
        &self,
        id: &str,
        version: i64,
        next: NextRun<'_>,
    ) -> Result<bool> {
        self.connection()
            .reschedule_attention_subscription(id, version, next)
    }

    pub fn enqueue_attention_digest(
        &self,
        subscription: &AttentionSubscription,
        due_at: Timestamp,
        next: NextRun<'_>,
        destination: &str,
        now: Timestamp,
    ) -> Result<Option<String>> {
        self.connection()
            .enqueue_attention_digest(subscription, due_at, next, destination, now)
    }

    pub fn pending_attention_digest_subscriptions(
        &self,
    ) -> Result<std::collections::HashSet<String>> {
        self.connection().pending_attention_digest_subscriptions()
    }

    pub fn due_attention_digests(&self, now: Timestamp) -> Result<Vec<DigestBatch>> {
        self.connection().due_attention_digests(now)
    }

    pub fn get_attention_digest(&self, id: &str) -> Result<Option<DigestBatch>> {
        self.connection().get_attention_digest(id)
    }

    pub fn list_attention_digests(&self, user_id: &str, limit: u32) -> Result<Vec<DigestBatch>> {
        self.connection().list_attention_digests(user_id, limit)
    }

    pub fn latest_attention_digests(&self, user_id: &str) -> Result<Vec<DigestBatch>> {
        self.connection().latest_attention_digests(user_id)
    }

    pub fn attention_deliveries(&self, subscription_id: &str) -> Result<Vec<DeliveredItem>> {
        self.connection().attention_deliveries(subscription_id)
    }

    pub fn attention_digest_snapshot(&self, id: &str) -> Result<Option<DigestSnapshot>> {
        self.connection().attention_digest_snapshot(id)
    }

    pub fn attention_subscription_snapshot(
        &self,
        id: &str,
    ) -> Result<Option<SubscriptionSnapshot>> {
        self.connection().attention_subscription_snapshot(id)
    }

    pub fn attention_subscription_current(
        &self,
        id: &str,
        version: i64,
        user_id: &str,
        user_revision: i64,
    ) -> Result<bool> {
        self.connection()
            .attention_subscription_current(id, version, user_id, user_revision)
    }

    pub fn claim_attention_digest(&self, id: &str, claim: &DigestClaim<'_>) -> Result<bool> {
        self.connection().claim_attention_digest(id, claim)
    }

    pub fn defer_attention_digest(&self, id: &str, until: Timestamp) -> Result<bool> {
        self.connection().defer_attention_digest(id, until)
    }

    pub fn cancel_attention_digest(&self, id: &str, note: &str, now: Timestamp) -> Result<bool> {
        self.connection().cancel_attention_digest(id, note, now)
    }

    pub fn attention_digest_sent(
        &self,
        id: &str,
        listed: &[DeliveredItem],
        now: Timestamp,
    ) -> Result<bool> {
        self.connection().attention_digest_sent(id, listed, now)
    }

    pub fn attention_digest_failed(
        &self,
        id: &str,
        error: &str,
        retry_at: Option<Timestamp>,
        now: Timestamp,
    ) -> Result<bool> {
        self.connection()
            .attention_digest_failed(id, error, retry_at, now)
    }

    pub fn prune_attention_digests(&self, now: Timestamp) -> Result<()> {
        self.connection().prune_attention_digests(now)
    }

    pub fn list_observed_repositories(&self) -> Result<Vec<ObservedRepository>> {
        self.connection().list_observed_repositories()
    }

    pub fn list_observed_threads(&self, repository: Option<&str>) -> Result<Vec<StoredThread>> {
        self.connection().list_observed_threads(repository)
    }

    pub fn count_overflowing_threads(&self) -> Result<std::collections::BTreeMap<String, u64>> {
        self.connection().count_overflowing_threads()
    }

    pub fn list_observation_signals(&self) -> Result<Vec<ObservationSignal>> {
        self.connection().list_observation_signals()
    }

    pub fn save_observation(
        &self,
        repository: &ObservedRepository,
        threads: &[StoredThread],
        signals: &[SignalUpdate],
        now: Timestamp,
    ) -> Result<()> {
        self.connection()
            .save_observation(repository, threads, signals, now)
    }

    pub fn forget_observed_repository(&self, repository: &str) -> Result<()> {
        self.connection().forget_observed_repository(repository)
    }
}
