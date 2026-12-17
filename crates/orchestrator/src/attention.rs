// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! The attention projection: what needs a person, derived from stored state only.
//!
//! Raw task state does not say whether a person is needed, so items are classified from source
//! ownership, the hold's reason and releases, publication policy and proposal state. An operator's
//! pause is deliberate silence. The projection reads only the database, never the forge, and runs
//! while automatic maintenance is paused.

use std::collections::BTreeMap;

use artidezi_config::model::{AttentionGrace, DeliveryMode};
use artidezi_contract::time::Timestamp;
use artidezi_store::model::*;

use crate::{Orchestrator, Result};

/// A worker without contact for this long does not count as serving its pool.
pub const WORKER_SILENCE_SECONDS: i64 = 300;

/// Events that show a done source assessment merged its source; discovery has yet to see it closed.
const SOURCE_MERGE_EVENTS: &[&str] = &["source.merge_accepted", "source.merge_observed"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Classification {
    pub kind: AttentionKind,
    pub reason: &'static str,
    pub since: Timestamp,
}

impl Classification {
    fn new(kind: AttentionKind, reason: &'static str, since: Timestamp) -> Self {
        Self {
            kind,
            reason,
            since,
        }
    }
}

fn decision(reason: &'static str, since: Timestamp) -> Option<Classification> {
    Some(Classification::new(AttentionKind::Decision, reason, since))
}

fn stuck(reason: &'static str, since: Timestamp) -> Option<Classification> {
    Some(Classification::new(AttentionKind::Stuck, reason, since))
}

/// What a hold asks for. Holds that automation releases by itself are waits; the rest need a person.
pub fn classify_hold(hold: &Hold) -> Option<Classification> {
    let since = hold.since;
    match hold.reason {
        HoldReason::OperatorPause => None,
        HoldReason::Question => decision("question", since),
        HoldReason::Budget => decision("budget", since),
        HoldReason::DeliveryStopped => decision("delivery_stopped", since),
        HoldReason::Intake => decision("intake", since),
        HoldReason::Unclassified => decision("unclassified", since),
        HoldReason::Delivery => stuck("delivery_retry", since),
        // Rechecked until the head's checks pass or a new head arrives.
        HoldReason::FailedChecks
            if hold.releases_on(HoldRelease::GreenChecks)
                || hold.releases_on(HoldRelease::NewHead) =>
        {
            stuck("failed_checks", since)
        }
        HoldReason::FailedChecks => decision("failed_checks", since),
        HoldReason::FailedRun if hold.waits() => stuck("run_retry", since),
        HoldReason::FailedRun => decision("failed_run", since),
        HoldReason::TemporaryBlocker if hold.waits() => stuck("blocker", since),
        HoldReason::TemporaryBlocker => decision("blocker", since),
    }
}

/// Stored facts about a source's latest task that its classification needs.
pub trait SourceFacts {
    /// Whether a done assessment delivered the change itself (a merge of the source or of an
    /// adaptation).
    fn delivered(&self, task: &Task) -> Result<bool>;
    /// Whether automation still merges the task's published adaptations without a person.
    fn adaptations_merge_automatically(&self, task: &Task) -> Result<bool>;
}

/// Classifies a tracked source by its hold, conflict and latest task.
pub fn classify_source(
    source: &TrackedPullRequest,
    task: Option<&Task>,
    facts: &dyn SourceFacts,
) -> Result<Option<Classification>> {
    if source.operator_paused() || source.closed {
        return Ok(None);
    }
    if let Some(hold) = &source.hold {
        // A held adaptation merge waits for automation only while automation may still merge it.
        // Reconciliation clears the hold otherwise, but not while automatic work is paused.
        if hold.reason == HoldReason::Delivery
            && let Some(task) = task.filter(|task| {
                task.state == TaskState::AwaitingReview
                    && task.delivery_mode != DeliveryMode::Shadow
                    && hold.task_id.as_ref() == Some(&task.id)
            })
            && !facts.adaptations_merge_automatically(task)?
        {
            return Ok(decision("review_needed", task.updated_at));
        }
        return Ok(classify_hold(hold));
    }
    if source.target_conflict.is_some() {
        return Ok(stuck("target_conflict", source.head_observed_at));
    }
    let Some(task) = task else {
        return Ok(None);
    };
    let since = task.updated_at;
    // A dry run published nothing, so its source's review and merge stay with people as usual.
    let dry_run = task.delivery_mode == DeliveryMode::Shadow;
    Ok(match task.state {
        TaskState::NeedsHuman => decision("needs_human", since),
        TaskState::WaitingForCi => stuck("waiting_for_ci", since),
        TaskState::WaitingToRetry => stuck("waiting_to_retry", since),
        TaskState::AwaitingReview if dry_run => None,
        TaskState::AwaitingReview if facts.adaptations_merge_automatically(task)? => {
            stuck("automatic_merge", since)
        }
        TaskState::AwaitingReview => decision("review_needed", since),
        // A retry's run continues the episode that its hold started.
        TaskState::Working => {
            let used = &source.reevaluations;
            (used.failed + used.target_change + used.retry_later + used.retry_later_slow > 0)
                .then(|| Classification::new(AttentionKind::Stuck, "retrying", task.created_at))
        }
        // The assessment is finished, but the source still waits for a person to merge it.
        TaskState::Done if !dry_run && !facts.delivered(task)? => decision("merge_needed", since),
        TaskState::Done | TaskState::Closed => None,
    })
}

/// Classifies a manual task by its own hold and state.
pub fn classify_manual_task(task: &Task, hold: Option<&Hold>) -> Option<Classification> {
    let since = task.updated_at;
    match task.state {
        TaskState::NeedsHuman | TaskState::WaitingToRetry if hold.is_some() => classify_hold(hold?),
        TaskState::NeedsHuman => decision("needs_human", since),
        TaskState::WaitingToRetry => stuck("waiting_to_retry", since),
        TaskState::WaitingForCi => stuck("waiting_for_ci", since),
        TaskState::AwaitingReview
            if task.delivery_mode == DeliveryMode::MergeRequestWithAutomerge =>
        {
            stuck("automatic_merge", since)
        }
        TaskState::AwaitingReview => decision("review_needed", since),
        TaskState::Working | TaskState::Done | TaskState::Closed => None,
    }
}

/// Classifies a fix task like a manual task, naming its decisions for fixes: an open fix PR is
/// **Fix ready for review** and anything else a person must do is **Fix needs attention**.
/// `problem` is when a problem its state does not show began, such as a conflict it gave up on.
pub fn classify_fix_task(
    task: &Task,
    hold: Option<&Hold>,
    problem: Option<Timestamp>,
) -> Option<Classification> {
    if let Some(since) = problem {
        return decision("fix_needs_attention", since);
    }
    let found = classify_manual_task(task, hold)?;
    Some(match (found.kind, found.reason) {
        (AttentionKind::Decision, "review_needed") => Classification {
            reason: "fix_review_needed",
            ..found
        },
        (AttentionKind::Decision, _) => Classification {
            reason: "fix_needs_attention",
            ..found
        },
        _ => found,
    })
}

/// Whether a worker can take work from its pool now.
pub fn worker_available(worker: &Worker, now: Timestamp) -> bool {
    !worker.quarantined
        && !worker.waiting_for_disk
        && !worker.drained
        && worker.cooldown_until.is_none_or(|until| until <= now)
        && (now - worker.last_seen).as_secs() <= WORKER_SILENCE_SECONDS
}

/// A pool with due work that no available worker can take. `can_run` applies the leasing rules
/// (harnesses, versions and tags) to an attempt and a worker's last offer. Drained workers are
/// deliberate: work that only drained workers could take stays silent.
pub fn classify_pool(
    configured: &[&str],
    workers: &[&Worker],
    waiting: &[&Attempt],
    can_run: &mut dyn FnMut(&Attempt, &Worker) -> bool,
    now: Timestamp,
) -> Option<Classification> {
    let configured: Vec<Option<&Worker>> = configured
        .iter()
        .map(|id| {
            workers
                .iter()
                .copied()
                .find(|worker| worker.worker_id == *id)
        })
        .collect();
    let mut unserved = |attempt: &Attempt| {
        let mut capable = Vec::new();
        for worker in &configured {
            match worker {
                // Waiting for disk space since it first connected, so it never offered anything:
                // what it could run is unknown.
                Some(worker) if worker.waiting_for_disk && worker.harnesses.is_empty() => {
                    capable.push(worker.drained)
                }
                Some(worker) if !can_run(attempt, worker) => {}
                Some(worker) if worker_available(worker, now) => return false,
                Some(worker) => capable.push(worker.drained),
                // Never connected: what it could run is unknown.
                None => capable.push(false),
            }
        }
        // Silent only when every worker that could take it was drained on purpose.
        capable.is_empty() || capable.contains(&false)
    };
    let oldest = waiting
        .iter()
        .filter(|attempt| unserved(attempt))
        .map(|attempt| attempt.not_before.unwrap_or(attempt.created_at))
        .min()?;
    Some(Classification::new(
        AttentionKind::System,
        "no_worker",
        oldest,
    ))
}

fn grace_seconds(grace: AttentionGrace, kind: AttentionKind) -> u32 {
    match kind {
        AttentionKind::Decision => grace.decision_seconds,
        AttentionKind::Stuck => grace.stuck_seconds,
        AttentionKind::People => grace.people_seconds,
        AttentionKind::System | AttentionKind::Unknown => grace.system_seconds,
    }
}

fn severity(kind: AttentionKind) -> AttentionSeverity {
    match kind {
        // Automation still owns a stuck item; a person may help, but nothing waits for them.
        AttentionKind::Stuck => AttentionSeverity::Info,
        _ => AttentionSeverity::Action,
    }
}

fn first_line(text: &str) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    line.trim().chars().take(200).collect()
}

impl SourceFacts for Orchestrator {
    fn delivered(&self, task: &Task) -> Result<bool> {
        Ok(self.db.task_has_event(&task.id, SOURCE_MERGE_EVENTS)?
            || self
                .db
                .list_merge_requests(&task.id)?
                .iter()
                .any(|mr| mr.state == MergeRequestState::Merged))
    }

    fn adaptations_merge_automatically(&self, task: &Task) -> Result<bool> {
        self.adaptation_merge_continues(task)
    }
}

impl Orchestrator {
    /// Recomputes the attention items from stored state. Reads only the database.
    pub fn project_attention_at(&mut self, now: Timestamp) -> Result<()> {
        let tasks: BTreeMap<String, Task> = self
            .db
            .list_tasks(None)?
            .into_iter()
            .map(|task| (task.id.clone(), task))
            .collect();
        let holds: BTreeMap<String, Hold> = self.db.list_task_holds()?.into_iter().collect();
        let mut observed = Vec::new();
        let mut observe = |subject: String,
                           project: Option<String>,
                           found: Classification,
                           details: AttentionDetails| {
            let grace = self.config.attention_grace(project.as_deref());
            observed.push(AttentionObservation {
                subject,
                project,
                kind: found.kind,
                severity: severity(found.kind),
                reason: found.reason.to_owned(),
                since: found.since,
                grace_seconds: grace_seconds(grace, found.kind),
                details,
            });
        };

        for source in self.db.list_pull_request_sources(None)? {
            let task = source.last_task_id.as_ref().and_then(|id| tasks.get(id));
            let Some(found) = classify_source(&source, task, &*self)? else {
                continue;
            };
            let details = AttentionDetails {
                label: format!("{} #{}", source.remote, source.number),
                task_number: task.map(|task| task.number),
                source_id: Some(source.id.clone()),
                untrusted_title: source.title.clone(),
                ..AttentionDetails::default()
            };
            observe(
                format!("source:{}", source.id),
                Some(source.project.clone()),
                found,
                details,
            );
        }
        for task in tasks.values().filter(|task| task.kind == TaskKind::Manual) {
            let Some(found) = classify_manual_task(task, holds.get(&task.id)) else {
                continue;
            };
            let details = AttentionDetails {
                label: format!("Task #{}", task.number),
                task_number: Some(task.number),
                untrusted_title: first_line(&task.instructions),
                ..AttentionDetails::default()
            };
            observe(
                format!("task:{}", task.id),
                Some(task.project.clone()),
                found,
                details,
            );
        }
        let (row_items, fix_problems) =
            crate::improvement_view::row_items(&self.db, &self.config, &tasks, now)?;
        for task in tasks
            .values()
            .filter(|task| task.kind == TaskKind::Improvement)
        {
            let problem = fix_problems.get(&task.id).copied();
            let Some(found) = classify_fix_task(task, holds.get(&task.id), problem) else {
                continue;
            };
            let fix = serde_json::from_str::<artidezi_config::ResolvedProjectPolicy>(
                &task.policy_snapshot,
            )
            .ok()
            .and_then(|policy| policy.improvement_fix);
            // Named by the issue it fixes, as improvement rows and incoming changes are.
            let row = match &fix {
                Some(fix) => self.db.get_improvement_issue(&fix.finding_id)?,
                None => None,
            };
            let details = AttentionDetails {
                label: match (&row, &fix) {
                    (Some(row), Some(fix)) => format!("{} #{}", row.remote, fix.issue_number),
                    _ => format!("Task #{}", task.number),
                },
                task_number: Some(task.number),
                untrusted_title: fix
                    .map_or_else(|| first_line(&task.instructions), |fix| fix.issue_title),
                ..AttentionDetails::default()
            };
            observe(
                format!("task:{}", task.id),
                Some(task.project.clone()),
                found,
                details,
            );
        }
        for (subject, project, found, details) in row_items {
            observe(subject, Some(project), found, details);
        }
        let workers = self.db.list_workers()?;
        let queued = self.db.attempts_in_state(AttemptState::Queued)?;
        let mut jobs = std::collections::HashMap::new();
        for (pool, definition) in &self.config.worker_pools {
            let configured: Vec<&str> = definition.workers.keys().map(String::as_str).collect();
            let known: Vec<&Worker> = workers
                .iter()
                .filter(|worker| worker.worker_pool == *pool)
                .collect();
            let waiting: Vec<&Attempt> = queued
                .iter()
                .filter(|attempt| {
                    attempt.worker_pool == *pool && attempt.not_before.is_none_or(|at| at <= now)
                })
                .collect();
            let mut can_run = |attempt: &Attempt, worker: &Worker| {
                jobs.entry(attempt.id.clone())
                    .or_insert_with(|| self.load_job(attempt).ok())
                    .as_ref()
                    .is_some_and(|job| job.runs_on_worker(&worker.harnesses, &worker.tags))
            };
            let Some(found) = classify_pool(&configured, &known, &waiting, &mut can_run, now)
            else {
                continue;
            };
            let details = AttentionDetails {
                label: format!("Worker pool {pool}"),
                worker_pool: Some(pool.clone()),
                ..AttentionDetails::default()
            };
            observe(format!("pool:{pool}"), None, found, details);
        }
        for (subject, project, found, details) in self.observation_items(now)? {
            observe(subject, Some(project), found, details);
        }
        self.db.apply_attention(&observed, now)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artidezi_contract::time::SignedDuration;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::parse_rfc3339("2026-01-01T00:00:00Z").unwrap()
            + SignedDuration::from_secs(seconds)
    }

    fn task(state: TaskState, policy: serde_json::Value) -> Task {
        Task {
            id: "task_1".into(),
            number: 1,
            project: "app".into(),
            kind: TaskKind::PullRequest,
            created_at: at(0),
            updated_at: at(10),
            created_by: "discovery".into(),
            instructions: "Evaluate".into(),
            delivery_mode: DeliveryMode::MergeRequest,
            agent_profile: "default".into(),
            policy_snapshot: policy.to_string(),
            policy_digest: String::new(),
            state,
            repositories: vec![],
        }
    }

    fn source() -> TrackedPullRequest {
        TrackedPullRequest {
            id: "source_1".into(),
            project: "app".into(),
            repository_id: "app".into(),
            forge: "forge".into(),
            remote: "org/app".into(),
            number: 12,
            url: "https://forge.example/org/app/pulls/12".into(),
            title: "Update dependency".into(),
            closed: false,
            handler_id: "updates".into(),
            observed_head: "a".repeat(40),
            head_observed_at: at(5),
            last_task_id: Some("task_1".into()),
            runs: 1,
            paused: false,
            status: String::new(),
            hold: None,
            follow_up: None,
            target_conflict: None,
            target_conflict_waived_head: None,
            reevaluations: Reevaluations::default(),
            queued_run_task_id: None,
        }
    }

    fn hold(reason: HoldReason) -> Hold {
        Hold {
            since: at(3),
            ..Hold::new(reason, "held")
        }
    }

    struct Facts {
        delivered: bool,
        merges: bool,
    }

    impl SourceFacts for Facts {
        fn delivered(&self, _: &Task) -> Result<bool> {
            Ok(self.delivered)
        }
        fn adaptations_merge_automatically(&self, _: &Task) -> Result<bool> {
            Ok(self.merges)
        }
    }

    fn classify_with(
        source: &TrackedPullRequest,
        task: Option<&Task>,
        delivered: bool,
        merges: bool,
    ) -> Option<(AttentionKind, &'static str)> {
        classify_source(source, task, &Facts { delivered, merges })
            .unwrap()
            .map(|found| (found.kind, found.reason))
    }

    fn classify(
        source: &TrackedPullRequest,
        task: Option<&Task>,
        delivered: bool,
    ) -> Option<(AttentionKind, &'static str)> {
        classify_with(source, task, delivered, false)
    }

    #[test]
    fn source_holds_need_a_person_only_when_automation_cannot_release_them() {
        use AttentionKind::*;
        let task = task(TaskState::NeedsHuman, serde_json::json!({}));
        let mut held = source();
        for (reason, expected) in [
            (HoldReason::Question, Some((Decision, "question"))),
            (HoldReason::Budget, Some((Decision, "budget"))),
            (HoldReason::Unclassified, Some((Decision, "unclassified"))),
            (
                HoldReason::DeliveryStopped,
                Some((Decision, "delivery_stopped")),
            ),
            (HoldReason::Delivery, Some((Stuck, "delivery_retry"))),
            (HoldReason::FailedChecks, Some((Decision, "failed_checks"))),
            (HoldReason::FailedRun, Some((Decision, "failed_run"))),
            // A person's pause is deliberate silence.
            (HoldReason::OperatorPause, None),
        ] {
            held.hold = Some(hold(reason));
            assert_eq!(classify(&held, Some(&task), false), expected, "{reason:?}");
        }
        assert_eq!(classify(&held, Some(&task), false), None);

        // needs_human with a failed-checks hold recovers by itself: a wait, not a decision.
        let mut checks = hold(HoldReason::FailedChecks);
        checks.releases = vec![HoldRelease::GreenChecks, HoldRelease::NewHead];
        held.hold = Some(checks);
        assert_eq!(
            classify(&held, Some(&task), false),
            Some((Stuck, "failed_checks"))
        );

        // A failed run with a scheduled retry waits; once the retries are used, a person decides.
        let mut retry = hold(HoldReason::FailedRun);
        retry.retry = Some(EvaluationRetry::Failed);
        held.hold = Some(retry);
        assert_eq!(
            classify(&held, Some(&task), false),
            Some((Stuck, "run_retry"))
        );
        let mut blocker = hold(HoldReason::TemporaryBlocker);
        blocker.retry = Some(EvaluationRetry::RetryLaterSlow);
        held.hold = Some(blocker);
        let facts = Facts {
            delivered: false,
            merges: false,
        };
        let found = classify_source(&held, Some(&task), &facts)
            .unwrap()
            .unwrap();
        assert_eq!((found.kind, found.reason), (Stuck, "blocker"));
        assert_eq!(found.since, at(3), "the episode starts when the hold did");
    }

    #[test]
    fn sources_are_classified_by_policy_and_proposal_state_not_raw_task_state() {
        use AttentionKind::*;
        let open = source();
        let review = task(TaskState::AwaitingReview, serde_json::json!({}));
        assert_eq!(
            classify(&open, Some(&review), false),
            Some((Decision, "review_needed"))
        );
        // Adaptations that still merge automatically once their checks pass are a wait; once the
        // configuration or a refusal stopped that, a person reviews them.
        assert_eq!(
            classify_with(&open, Some(&review), false, true),
            Some((Stuck, "automatic_merge"))
        );
        assert_eq!(
            classify_with(&open, Some(&review), false, false),
            Some((Decision, "review_needed"))
        );

        // A held adaptation merge waits only while automation may still merge it.
        let mut retrying = open.clone();
        let mut delivery = hold(HoldReason::Delivery);
        delivery.task_id = Some(review.id.clone());
        retrying.hold = Some(delivery.clone());
        assert_eq!(
            classify_with(&retrying, Some(&review), false, true),
            Some((Stuck, "delivery_retry"))
        );
        assert_eq!(
            classify_with(&retrying, Some(&review), false, false),
            Some((Decision, "review_needed"))
        );
        // Another task's hold is classified on its own.
        delivery.task_id = Some("task_0".into());
        retrying.hold = Some(delivery);
        assert_eq!(
            classify_with(&retrying, Some(&review), false, false),
            Some((Stuck, "delivery_retry"))
        );

        // A finished comment-only assessment whose source still waits for a person to merge it.
        let done = task(TaskState::Done, serde_json::json!({}));
        assert_eq!(
            classify(&open, Some(&done), false),
            Some((Decision, "merge_needed"))
        );
        // ArtiDezi merged it (or an adaptation): discovery just hasn't seen the closure yet.
        assert_eq!(classify(&open, Some(&done), true), None);
        let mut closed = open.clone();
        closed.closed = true;
        assert_eq!(classify(&closed, Some(&done), false), None);

        for (state, expected) in [
            (TaskState::WaitingForCi, Some((Stuck, "waiting_for_ci"))),
            (TaskState::WaitingToRetry, Some((Stuck, "waiting_to_retry"))),
            (TaskState::NeedsHuman, Some((Decision, "needs_human"))),
            (TaskState::Working, None),
            (TaskState::Closed, None),
        ] {
            let task = task(state, serde_json::json!({}));
            assert_eq!(classify(&open, Some(&task), false), expected, "{state:?}");
        }
        assert_eq!(classify(&open, None, false), None);

        // A retry's run keeps the episode open, slow retries included.
        let working = task(TaskState::Working, serde_json::json!({}));
        for retry in [
            EvaluationRetry::Failed,
            EvaluationRetry::TargetChange,
            EvaluationRetry::RetryLater,
            EvaluationRetry::RetryLaterSlow,
        ] {
            let mut retrying = open.clone();
            retrying.reevaluations.count(retry);
            assert_eq!(
                classify(&retrying, Some(&working), false),
                Some((Stuck, "retrying")),
                "{retry:?}"
            );
        }

        let mut conflict = open.clone();
        conflict.target_conflict = Some(TargetConflict {
            head: "a".repeat(40),
            target: "b".repeat(40),
            paths: vec!["Cargo.lock".into()],
        });
        assert_eq!(
            classify(&conflict, None, false),
            Some((Stuck, "target_conflict"))
        );
    }

    #[test]
    fn dry_runs_leave_review_and_merge_to_people_but_report_other_problems() {
        use AttentionKind::*;
        let open = source();
        let shadow = |state| {
            let mut task = task(state, serde_json::json!({}));
            task.delivery_mode = DeliveryMode::Shadow;
            task
        };
        // ArtiDezi published nothing, so people handle the source PR as usual.
        assert_eq!(classify(&open, Some(&shadow(TaskState::Done)), false), None);
        assert_eq!(
            classify_with(
                &open,
                Some(&shadow(TaskState::AwaitingReview)),
                false,
                false
            ),
            None
        );
        // A question or a failed run held for a person still needs one.
        assert_eq!(
            classify(&open, Some(&shadow(TaskState::NeedsHuman)), false),
            Some((Decision, "needs_human"))
        );
        let mut held = open.clone();
        held.hold = Some(hold(HoldReason::FailedRun));
        assert_eq!(
            classify(&held, Some(&shadow(TaskState::NeedsHuman)), false),
            Some((Decision, "failed_run"))
        );
    }

    #[test]
    fn manual_tasks_follow_their_hold_and_delivery_mode() {
        use AttentionKind::*;
        let mut manual = task(TaskState::AwaitingReview, serde_json::json!({}));
        manual.kind = TaskKind::Manual;
        let kind = |task: &Task, hold: Option<&Hold>| {
            classify_manual_task(task, hold).map(|found| (found.kind, found.reason))
        };
        assert_eq!(kind(&manual, None), Some((Decision, "review_needed")));
        manual.delivery_mode = DeliveryMode::MergeRequestWithAutomerge;
        assert_eq!(kind(&manual, None), Some((Stuck, "automatic_merge")));
        manual.state = TaskState::WaitingToRetry;
        assert_eq!(
            kind(&manual, Some(&hold(HoldReason::Delivery))),
            Some((Stuck, "delivery_retry"))
        );
        manual.state = TaskState::NeedsHuman;
        assert_eq!(
            kind(&manual, Some(&hold(HoldReason::DeliveryStopped))),
            Some((Decision, "delivery_stopped"))
        );
        assert_eq!(kind(&manual, None), Some((Decision, "needs_human")));
        manual.state = TaskState::Working;
        assert_eq!(kind(&manual, Some(&hold(HoldReason::Delivery))), None);
    }

    #[test]
    fn fix_tasks_name_their_decisions_for_fixes() {
        use AttentionKind::*;
        let mut fix = task(TaskState::AwaitingReview, serde_json::json!({}));
        fix.kind = TaskKind::Improvement;
        let kind = |task: &Task, hold: Option<&Hold>, problem: Option<Timestamp>| {
            classify_fix_task(task, hold, problem).map(|found| (found.kind, found.reason))
        };
        assert_eq!(
            kind(&fix, None, None),
            Some((Decision, "fix_review_needed"))
        );
        // A problem its state does not show, such as a conflict it gave up on, wins.
        assert_eq!(
            classify_fix_task(&fix, None, Some(at(5))),
            Some(Classification::new(Decision, "fix_needs_attention", at(5)))
        );
        fix.state = TaskState::NeedsHuman;
        assert_eq!(
            kind(&fix, Some(&hold(HoldReason::Question)), None),
            Some((Decision, "fix_needs_attention"))
        );
        // Waits stay waits.
        fix.state = TaskState::WaitingToRetry;
        assert_eq!(
            kind(&fix, Some(&hold(HoldReason::Delivery)), None),
            Some((Stuck, "delivery_retry"))
        );
        fix.state = TaskState::Working;
        assert_eq!(kind(&fix, None, None), None);
    }

    #[test]
    fn pools_need_attention_only_when_no_worker_can_take_waiting_work() {
        let worker = |id: &str, seen: i64| Worker {
            worker_pool: "pool".into(),
            worker_id: id.into(),
            last_seen: at(seen),
            quarantined: false,
            waiting_for_disk: false,
            drained: false,
            harnesses: vec![],
            tags: vec![],
            cooldown_until: None,
            attempt_id: None,
            task_number: None,
            lease_expires_at: None,
        };
        let attempt = Attempt {
            id: "attempt".into(),
            task_id: "task".into(),
            number: 1,
            state: AttemptState::Queued,
            created_at: at(100),
            updated_at: at(100),
            worker_pool: "pool".into(),
            job: artidezi_contract::common::ArtifactRef {
                sha256: "0".repeat(64),
                size: 0,
            },
            human_feedback: None,
            not_before: None,
            attempt_record: None,
            result: None,
            outcome: None,
            validation_problems: vec![],
        };
        let now = at(1_000);
        let online = worker("one", 990);
        let offline = worker("two", 0);
        let mut drained = worker("three", 990);
        drained.drained = true;
        let pool = |configured: &[&str], workers: &[&Worker], waiting: &[&Attempt]| {
            classify_pool(configured, workers, waiting, &mut |_, _| true, now)
                .map(|found| (found.reason, found.since))
        };
        // No waiting work, or one worker still serving: nothing to report.
        assert_eq!(pool(&["one", "two"], &[&online, &offline], &[]), None);
        assert_eq!(
            pool(&["one", "two"], &[&online, &offline], &[&attempt]),
            None
        );
        // Lost, never connected or cooling down while work waits.
        assert_eq!(
            pool(&["two", "four"], &[&offline], &[&attempt]),
            Some(("no_worker", at(100)))
        );
        let mut cooling = worker("one", 990);
        cooling.cooldown_until = Some(at(2_000));
        assert!(pool(&["one"], &[&cooling], &[&attempt]).is_some());
        // A worker waiting for disk space takes nothing either,
        let mut full = worker("one", 990);
        full.waiting_for_disk = true;
        assert!(pool(&["one"], &[&full], &[&attempt]).is_some());
        // and one that has waited since it started has offered nothing, so what it could run is
        // unknown: next to a drained worker, that is not a deliberate stop.
        let offered = |_: &Attempt, worker: &Worker| !worker.harnesses.is_empty();
        let mut drained_offering = drained.clone();
        drained_offering.harnesses = vec![artidezi_contract::wire::AdvertisedHarness {
            name: "codex".into(),
            version: "1".into(),
        }];
        assert!(
            classify_pool(
                &["one", "three"],
                &[&full, &drained_offering],
                &[&attempt],
                &mut { offered },
                now
            )
            .is_some()
        );
        assert!(
            classify_pool(
                &["three"],
                &[&drained_offering],
                &[&attempt],
                &mut { offered },
                now
            )
            .is_none()
        );
        // Everything drained on purpose stays silent; drained plus lost does not.
        assert_eq!(pool(&["three"], &[&drained], &[&attempt]), None);
        assert!(pool(&["three", "two"], &[&drained, &offline], &[&attempt]).is_some());

        // Only workers whose last offer meets the attempt's requirements count, as for leasing:
        // an incompatible worker still polling does not serve it.
        let mut capable = worker("capable", 0);
        capable.tags = vec!["gpu".into()];
        let mut polling = worker("polling", 990);
        polling.tags = vec!["cpu".into()];
        let mut by_tag = |_: &Attempt, worker: &Worker| worker.tags.iter().any(|tag| tag == "gpu");
        let configured = ["capable", "polling"];
        let workers = [&capable, &polling];
        assert_eq!(
            classify_pool(&configured, &workers, &[&attempt], &mut by_tag, now)
                .map(|found| (found.kind, found.reason)),
            Some((AttentionKind::System, "no_worker"))
        );
        capable.last_seen = at(990);
        let workers = [&capable, &polling];
        assert_eq!(
            classify_pool(&configured, &workers, &[&attempt], &mut by_tag, now),
            None
        );
        // A drained capable worker is a deliberate stop, even beside an incompatible lost one.
        capable.drained = true;
        polling.last_seen = at(0);
        let workers = [&capable, &polling];
        assert_eq!(
            classify_pool(&configured, &workers, &[&attempt], &mut by_tag, now),
            None
        );
    }
}
