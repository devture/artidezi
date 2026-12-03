// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! The forge side of fixing improvement issues, in the [`ImprovementReporter`]'s passes and under
//! its rules: every request on the improvement lane and within the pass's deadline, every row
//! reread and changed only from the state it was read in.
//!
//! Once per discovery interval of each project, the pass decides for the assessments whose fix
//! rows wait whether the assessed change's delivery has settled (read-only, since terminal tasks
//! are not reconciled anywhere else), and reconciles every row whose issue is not known to be
//! closed: one complete listing of the label's open issues per repository, then an individual read
//! of each recorded issue missing from it. On every pass it closes the issues whose fix merged or
//! no longer applies, each comment and close with a plan and a receipt, and confirms the issues of
//! fix tasks about to act on their behalf, which the controller requires without a forge request
//! of its own.
//!
//! [`ImprovementReporter`]: crate::ImprovementReporter

use std::collections::BTreeSet;

use artidezi_config::ResolvedProjectPolicy;
use artidezi_config::model::same_bot_login;
use artidezi_contract::time::{SignedDuration, Timestamp};
use artidezi_forge::MergeRequestState as RemoteState;
use artidezi_store::model::*;

use crate::fix_tasks::{IssueStanding, standing};
use crate::improvement_issues::{FrozenForge, Pass, finding_marker};
use crate::improvements::standalone_marker;
use crate::instance_guard::{Guarded, delivery_instance_changed, frozen_policy};
use crate::{OrchestratorError, Result};

/// Issue closes per pass at most; each takes several requests.
const CLOSES_PER_PASS: u32 = 8;
const COMMENT_PLANNED: &str = "fix.issue_comment_planned";
const CLOSE_PLANNED: &str = "fix.issue_close_planned";

/// The marker of the comment ArtiDezi posts before closing a row's issue.
fn close_marker(finding_id: &str) -> String {
    finding_marker(&format!("{finding_id}:close"))
}

/// How often a project's rows are checked when its discovery names no interval.
const DEFAULT_CHECK_SECONDS: u32 = 300;

/// Where an assessed change's delivery stands.
enum Delivery {
    /// An adaptation proposal may still be open, or the source is open and nothing merged.
    Unsettled,
    Settled(FixGate, serde_json::Value),
}

fn invalid(message: impl Into<String>) -> OrchestratorError {
    OrchestratorError::Invalid(message.into())
}

/// How soon the delivery or close of a row left for another forge instance is looked at again.
const INSTANCE_RECHECK: SignedDuration = SignedDuration::from_mins(5);

impl Pass<'_> {
    /// Leaves a row of another forge instance as it is, in its state, with why noted on it; with
    /// `defer`, its delivery or close waits for [`INSTANCE_RECHECK`] before it is looked at again.
    pub(crate) fn leave_for_instance(
        &self,
        row: &ImprovementIssue,
        reason: &str,
        defer: bool,
        now: Timestamp,
    ) -> Result<()> {
        self.state.db.leave_improvement_issue(
            &row.finding_id,
            row.state,
            &format!("left as it is: {reason}"),
            defer.then(|| now + INSTANCE_RECHECK),
            now,
        )?;
        Ok(())
    }
}

impl Pass<'_> {
    /// The fix checks of every project whose discovery interval has passed since its last check.
    /// A project whose checks were cut short by the deadline is checked again by the next pass.
    pub(crate) fn check_fixes(&self, now: Timestamp, errors: &mut Vec<String>) -> Result<()> {
        self.close_issues(now, errors)?;
        let db = &self.state.db;
        let mut projects: BTreeSet<String> = BTreeSet::new();
        for task_id in db.unsettled_fix_tasks()? {
            projects.insert(db.get_task(&task_id)?.project);
        }
        projects.extend(
            db.open_improvement_issues()?
                .into_iter()
                .map(|row| row.project),
        );
        for project in projects {
            if self.stopped() {
                errors.push(self.stop_reason().into());
                return Ok(());
            }
            if !self.project_due(&project, now) {
                continue;
            }
            self.settle_delivery_gates(&project, now, errors)?;
            if !self.stopped() {
                self.reconcile_issues(&project, now, errors)?;
            }
            if self.stopped() {
                errors.push(self.stop_reason().into());
                return Ok(());
            }
            self.checked
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(project, now);
        }
        Ok(())
    }

    fn project_due(&self, project: &str, now: Timestamp) -> bool {
        let interval = self
            .state
            .config
            .projects
            .get(project)
            .and_then(|project| project.pull_requests.as_ref())
            .map_or(DEFAULT_CHECK_SECONDS, |discovery| {
                discovery.poll_interval_seconds
            });
        self.checked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(project)
            .is_none_or(|last| {
                now.duration_since(*last) >= SignedDuration::from_secs(i64::from(interval))
                    || now < *last
            })
    }

    /// Settles the delivery gate of each of the project's assessments whose fix rows wait for it.
    fn settle_delivery_gates(
        &self,
        project: &str,
        now: Timestamp,
        errors: &mut Vec<String>,
    ) -> Result<()> {
        let db = &self.state.db;
        for task_id in db.unsettled_fix_tasks()? {
            if self.stopped() {
                return Ok(());
            }
            let task = db.get_task(&task_id)?;
            if task.project != project {
                continue;
            }
            // On another instance the source's and the proposals' numbers name other pull
            // requests, or none: nothing is read there, and the gate stays unsettled.
            let policy = frozen_policy(&task)?;
            if let Some(reason) = delivery_instance_changed(&self.state.config, &policy) {
                for row in db.open_improvement_issues()? {
                    if row.task_id == task.id && row.kind == ImprovementIssueKind::Fix {
                        self.leave_for_instance(&row, &reason, false, now)?;
                    }
                }
                continue;
            }
            match self.delivery(&task, &policy) {
                Ok(Delivery::Settled(gate, payload)) => {
                    db.settle_fix_gate(&task.id, gate, payload, now)?;
                }
                Ok(Delivery::Unsettled) => {}
                Err(error @ OrchestratorError::Store(_)) => return Err(error),
                // A failed or incomplete read leaves the gate unsettled until a later check.
                Err(error) => errors.push(format!("delivery of {}: {error}", task.id)),
            }
        }
        Ok(())
    }

    /// Whether the assessed change's delivery settled: none of the task's adaptation proposals is
    /// open, and one of them merged or the source closed. Read-only: recorded proposals, plans
    /// without a receipt (by their branch) and the source, on the improvement lane.
    fn delivery(&self, task: &Task, policy: &ResolvedProjectPolicy) -> Result<Delivery> {
        // Reached only for an assessment whose instances are the frozen ones; the guard refuses
        // the reads otherwise.
        let forge = |id: &str| self.frozen_forge(policy, id)?.required();
        let source = policy
            .source_pull_request
            .as_ref()
            .ok_or_else(|| invalid("the assessment has no source"))?;
        let repository = |id: &str| {
            policy
                .repositories
                .get(id)
                .ok_or_else(|| invalid(format!("repository {id} is not in the task's policy")))
        };
        let source_repository = repository(&source.repository_id)?;
        let pull = forge(&source.repository_id)?
            .client()?
            .get_merge_request(&source_repository.remote, source.number)?;
        let mut proposals = Vec::new();
        let recorded = self.state.db.list_merge_requests(&task.id)?;
        for mr in &recorded {
            let repo = repository(&mr.repository_id)?;
            let info = forge(&mr.repository_id)?
                .client()?
                .get_merge_request(&repo.remote, mr.number)?;
            proposals.push((mr.repository_id.clone(), Some(mr.number), info.state));
        }
        // A plan without a receipt may stand for a proposal whose creation response was lost:
        // it counts as open until its branch shows no open proposal.
        let mut plans = BTreeSet::new();
        for event in self.state.db.list_events(&task.id)? {
            if event.kind != "publication.planned" {
                continue;
            }
            let (Some(id), Some(branch)) = (
                event.payload["repository"].as_str(),
                event.payload["branch"].as_str(),
            ) else {
                continue;
            };
            if recorded
                .iter()
                .any(|mr| mr.repository_id == id && mr.source_branch == branch)
            {
                continue;
            }
            plans.insert((id.to_owned(), branch.to_owned()));
        }
        for (id, branch) in plans {
            let repo = repository(&id)?;
            let found = forge(&id)?
                .client()?
                .proposals_for_branch(&repo.remote, &branch)?;
            let state = if found.iter().any(|info| info.state == RemoteState::Open) {
                RemoteState::Open
            } else if found.iter().any(|info| info.state == RemoteState::Merged) {
                RemoteState::Merged
            } else {
                RemoteState::Closed
            };
            proposals.push((id, None, state));
        }
        let name = |state: RemoteState| match state {
            RemoteState::Open => "open",
            RemoteState::Merged => "merged",
            RemoteState::Closed => "closed",
        };
        if proposals
            .iter()
            .any(|(_, _, state)| *state == RemoteState::Open)
        {
            return Ok(Delivery::Unsettled);
        }
        let adaptation_merged = proposals
            .iter()
            .any(|(_, _, state)| *state == RemoteState::Merged);
        let gate = if adaptation_merged || pull.state == RemoteState::Merged {
            FixGate::Landed
        } else if pull.state == RemoteState::Closed {
            FixGate::NotLanded
        } else {
            return Ok(Delivery::Unsettled);
        };
        Ok(Delivery::Settled(
            gate,
            serde_json::json!({
                "source": name(pull.state),
                "proposals": proposals.iter().map(|(id, number, state)| serde_json::json!({
                    "repository": id, "number": number, "state": name(*state),
                })).collect::<Vec<_>>(),
            }),
        ))
    }
}

impl Pass<'_> {
    /// Closes issues whose fix merged or no longer applies: a fresh read first (an issue that is
    /// already closed, unlabelled or gone just ends the row), then the comment and the close, each
    /// planned before and receipted after. A retry finds a lost comment by its marker and a lost
    /// close by reading the issue.
    fn close_issues(&self, now: Timestamp, errors: &mut Vec<String>) -> Result<()> {
        let db = &self.state.db;
        for row in db.issue_closes_due(now, CLOSES_PER_PASS)? {
            if self.stopped() {
                errors.push(self.stop_reason().into());
                return Ok(());
            }
            // Maintenance may have changed the row since it was listed.
            let Some(row) = db
                .get_improvement_issue(&row.finding_id)?
                .filter(|row| row.state == ImprovementIssueState::Open)
                .filter(|row| row.close_comment.is_some())
            else {
                continue;
            };
            // On another instance the row's number names another issue: the close waits.
            let forge = match self.row_forge(&row)? {
                Guarded::Same(forge) => forge,
                Guarded::Other(reason) => {
                    self.leave_for_instance(&row, &reason, true, now)?;
                    continue;
                }
            };
            match self.close_issue(&forge, &row) {
                Ok(()) => {}
                Err(error @ OrchestratorError::Store(_)) => return Err(error),
                Err(error) if self.stopped() => {
                    errors.push(format!("issue close of {}: {error}", row.finding_id));
                    errors.push(self.stop_reason().into());
                    return Ok(());
                }
                Err(error) => {
                    errors.push(format!("issue close of {}: {error}", row.finding_id));
                    self.issue_close_failed(&row, &error, now)?;
                }
            }
        }
        Ok(())
    }

    fn close_issue(&self, forge: &FrozenForge<'_>, row: &ImprovementIssue) -> Result<()> {
        let db = &self.state.db;
        let now = Timestamp::now();
        let number = row
            .issue_number
            .ok_or_else(|| invalid("the row has no issue"))?;
        if let Err(reason) = self.improvement_write_authority(row) {
            db.change_fix_row(
                &row.finding_id,
                None,
                &FixRowChange {
                    close_comment: Some(None),
                    observation: Some(reason.clone()),
                    ..FixRowChange::event(
                        "improvement.write_refused",
                        serde_json::json!({"repository": row.repository_id, "reason": reason}),
                    )
                },
                now,
            )?;
            return Ok(());
        }
        let label = self.state.config.projects[&row.project]
            .improvements
            .as_ref()
            .map(|improvements| improvements.label.clone())
            .ok_or_else(|| invalid("the project no longer has improvements"))?;
        let bot_login = row.forge_bot_login.clone().unwrap_or_default();
        let lookup = forge.client()?.get_issue(&row.remote, number)?;
        match standing(row, lookup, &label, &bot_login)? {
            IssueStanding::Current => {}
            // Already closed, also by a close whose response was lost: that is the receipt.
            IssueStanding::Ended(change) => {
                db.change_improvement_issue(
                    &row.finding_id,
                    ImprovementIssueState::Open,
                    &change,
                    now,
                )?;
                return Ok(());
            }
            IssueStanding::Foreign(reason) => {
                db.change_fix_row(
                    &row.finding_id,
                    None,
                    &FixRowChange {
                        close_comment: Some(None),
                        observation: Some(reason.clone()),
                        ..FixRowChange::event(
                            "fix.issue_close_refused",
                            serde_json::json!({"issue": number, "reason": reason}),
                        )
                    },
                    now,
                )?;
                return Ok(());
            }
        }
        let marker = close_marker(&row.finding_id);
        let events = db.list_events(&row.task_id)?;
        let plan = |kind: &str| {
            events
                .iter()
                .find(|event| {
                    event.kind == kind && event.payload["finding_id"] == row.finding_id.as_str()
                })
                .cloned()
        };
        let commented = events.iter().any(|event| {
            event.kind == "fix.issue_commented"
                && event.payload["finding_id"] == row.finding_id.as_str()
        });
        if !commented {
            let body = format!(
                "{}\n\n{marker}",
                row.close_comment.as_deref().unwrap_or_default()
            );
            let mut posted = None;
            if let Some(plan) = plan(COMMENT_PLANNED) {
                posted = forge
                    .client()?
                    .list_issue_comments(&row.remote, number, Some(plan.at))?
                    .into_iter()
                    .find(|comment| {
                        standalone_marker(&comment.body) == Some(marker.as_str())
                            && same_bot_login(&comment.author.login, &bot_login)
                    });
            } else {
                self.before_write()?;
                db.record_event(
                    Some(&row.task_id),
                    Some(&row.attempt_id),
                    "orchestrator",
                    COMMENT_PLANNED,
                    serde_json::json!({"finding_id": row.finding_id, "issue": number, "body_sha256": crate::source_publish::digest(&body)}),
                )?;
            }
            let comment = match posted {
                Some(comment) => comment,
                None => forge
                    .client()?
                    .comment_on_issue(&row.remote, number, &body)?,
            };
            db.record_event(
                Some(&row.task_id),
                Some(&row.attempt_id),
                "orchestrator",
                "fix.issue_commented",
                serde_json::json!({"finding_id": row.finding_id, "issue": number, "comment_id": comment.id, "url": comment.url}),
            )?;
        }
        if plan(CLOSE_PLANNED).is_none() {
            self.before_write()?;
            db.record_event(
                Some(&row.task_id),
                Some(&row.attempt_id),
                "orchestrator",
                CLOSE_PLANNED,
                serde_json::json!({"finding_id": row.finding_id, "issue": number}),
            )?;
        }
        let closed = forge.client()?.close_issue(&row.remote, number)?;
        let at = match closed.state {
            artidezi_forge::IssueState::Closed { at } => at,
            artidezi_forge::IssueState::Open => {
                return Err(invalid(format!(
                    "the forge did not confirm closing #{number}"
                )));
            }
        };
        db.change_improvement_issue(
            &row.finding_id,
            ImprovementIssueState::Open,
            &ImprovementIssueChange {
                state: ImprovementIssueState::Closed,
                issue: None,
                retry_count: Some(0),
                next_attempt_at: None,
                event: "improvement.issue_closed".into(),
                payload: serde_json::json!({"issue": number, "closed_at": at, "by": "artidezi"}),
            },
            now,
        )?;
        db.request_improvement_issue_snapshot_refresh(&row.forge, &row.remote)?;
        Ok(())
    }

    /// A failed issue close retries temporary failures on the delivery-retry schedule; anything
    /// else, or a used-up schedule, drops the close for a person.
    fn issue_close_failed(
        &self,
        row: &ImprovementIssue,
        error: &OrchestratorError,
        now: Timestamp,
    ) -> Result<()> {
        let db = &self.state.db;
        let task = db.get_task(&row.task_id)?;
        if error.is_temporary()
            && let Some(mut retry) =
                self.improvement_retry(&task, row, error.to_string(), error, now)
        {
            retry.state = ImprovementIssueState::Open;
            db.change_improvement_issue(&row.finding_id, ImprovementIssueState::Open, &retry, now)?;
            return Ok(());
        }
        let reason = format!("closing the issue failed: {error}");
        db.change_fix_row(
            &row.finding_id,
            None,
            &FixRowChange {
                close_comment: Some(None),
                observation: Some(reason.clone()),
                ..FixRowChange::event(
                    "fix.issue_close_failed",
                    serde_json::json!({"issue": row.issue_number, "reason": reason}),
                )
            },
            now,
        )?;
        Ok(())
    }
}

/// Issue reads per pass at most for fix admission; each row takes two or three requests.
const CONTEXTS_PER_PASS: usize = 8;
/// A stored read of a waiting row's issue is repeated once it is this old, well within
/// [`crate::fix_tasks::FIX_CONTEXT_MAX_AGE`], so that admission finds a recent one.
const CONTEXT_REFRESH: SignedDuration = SignedDuration::from_mins(10);

impl Pass<'_> {
    /// Reads the issues of each project's earliest waiting batch for fix admission, which sends
    /// no issue request of its own: the issue must still be open, labelled and the planned issue
    /// by the bot with the marker, and the task sees its title, body and latest comments. An issue
    /// that ended ends its row, as reconciliation does; one that is no longer ArtiDezi's is
    /// stored as such and left out by admission. A failed read leaves the row's last read, which
    /// admission accepts only while it is recent.
    pub(crate) fn gather_fix_contexts(
        &self,
        now: Timestamp,
        errors: &mut Vec<String>,
    ) -> Result<()> {
        let db = &self.state.db;
        let mut remaining = CONTEXTS_PER_PASS;
        for (project, _) in crate::fix_tasks::fix_projects(&self.state.config) {
            let waiting = db.waiting_fix_rows(&project)?;
            for row in crate::fix_tasks::head_batch(&waiting) {
                // On another instance the row's number names another issue: nothing is read
                // there, the row's last read stays, and admission leaves the row out.
                let forge = match self.row_forge(row)? {
                    Guarded::Same(forge) => forge,
                    Guarded::Other(reason) => {
                        self.leave_for_instance(row, &reason, false, now)?;
                        continue;
                    }
                };
                if db
                    .fix_context(&row.finding_id)?
                    .is_some_and(|(_, read_at)| read_at > now - CONTEXT_REFRESH && read_at <= now)
                {
                    continue;
                }
                if remaining == 0 {
                    return Ok(());
                }
                if self.stopped() {
                    errors.push(self.stop_reason().into());
                    return Ok(());
                }
                remaining -= 1;
                match self.read_fix_context(&forge, row, now) {
                    Ok(()) => {}
                    Err(error @ OrchestratorError::Store(_)) => return Err(error),
                    Err(error) if self.stopped() => {
                        errors.push(format!("issue of {}: {error}", row.finding_id));
                        errors.push(self.stop_reason().into());
                        return Ok(());
                    }
                    Err(error) => errors.push(format!("issue of {}: {error}", row.finding_id)),
                }
            }
        }
        Ok(())
    }

    fn read_fix_context(
        &self,
        forge: &FrozenForge<'_>,
        row: &ImprovementIssue,
        now: Timestamp,
    ) -> Result<()> {
        let db = &self.state.db;
        let number = row
            .issue_number
            .ok_or_else(|| invalid("the row has no issue"))?;
        let label = self
            .state
            .config
            .projects
            .get(&row.project)
            .and_then(|project| project.improvements.as_ref())
            .map(|improvements| improvements.label.clone())
            .ok_or_else(|| invalid("the project no longer has improvements"))?;
        let bot_login = self
            .state
            .config
            .forges
            .get(&row.forge)
            .map(|forge| forge.bot_login.clone())
            .ok_or_else(|| invalid("the forge is no longer configured"))?;
        let lookup = forge.client()?.get_issue(&row.remote, number)?;
        // Forges also answer "not found" when the repository's issues are not readable: an issue
        // counts as gone only when a listing of the same repository succeeds.
        if matches!(lookup, artidezi_forge::IssueLookup::Gone) {
            forge
                .client()?
                .list_open_issues_with_label(&row.remote, &label)?;
        }
        let issue = match &lookup {
            artidezi_forge::IssueLookup::Found(issue) => Some(issue.clone()),
            _ => None,
        };
        let context = match standing(row, lookup, &label, &bot_login)? {
            IssueStanding::Ended(change) => {
                db.change_improvement_issue(
                    &row.finding_id,
                    ImprovementIssueState::Open,
                    &change,
                    now,
                )?;
                return Ok(());
            }
            IssueStanding::Foreign(reason) => FixContext {
                url: String::new(),
                title: String::new(),
                body: String::new(),
                comments: Vec::new(),
                total_comments: 0,
                foreign: Some(reason),
            },
            IssueStanding::Current => {
                let issue = issue.ok_or_else(|| invalid("the issue read found no issue"))?;
                let comments = forge.client()?.latest_issue_comments(
                    &row.remote,
                    number,
                    crate::fix_tasks::ISSUE_COMMENTS,
                )?;
                crate::fix_tasks::fix_context(&issue, comments)
            }
        };
        db.store_fix_context(&row.finding_id, &context, now)?;
        Ok(())
    }
}

/// Issue confirmations per pass at most; each takes one request, two for an issue not found.
const CONFIRMATIONS_PER_PASS: usize = 8;
/// A confirmation is repeated once it is this old, well within
/// [`crate::fix_tasks::FIX_CONFIRMATION_MAX_AGE`], so that a result arriving finds a recent one.
const CONFIRMATION_REFRESH: SignedDuration = SignedDuration::from_mins(5);
/// A failed confirmation is tried again after this, doubled for each further failure in a row up
/// to [`CONFIRMATION_BACKOFF_MAX`].
const CONFIRMATION_BACKOFF: SignedDuration = SignedDuration::from_mins(1);
const CONFIRMATION_BACKOFF_MAX: SignedDuration = SignedDuration::from_mins(30);

/// How long a confirmation waits after `failures` failed reads in a row.
fn confirmation_backoff(failures: u32) -> SignedDuration {
    let factor = 1_i32 << failures.saturating_sub(1).min(5);
    (CONFIRMATION_BACKOFF * factor).min(CONFIRMATION_BACKOFF_MAX)
}

/// A fix task whose issue is due for a confirmation.
struct DueConfirmation<'p> {
    /// The forge of the row's instance.
    forge: FrozenForge<'p>,
    row: ImprovementIssue,
    task_id: String,
    attempt_id: String,
    /// Whether its attempt still runs, rather than its accepted result waiting.
    running: bool,
    /// The last attempt for this task, if any.
    previous: Option<FixConfirmationAttempt>,
}

impl Pass<'_> {
    /// Confirms the issues of fix tasks that are about to act on their behalf, for the
    /// controller, which sends no issue request of its own before such an effect: tasks whose
    /// accepted result waits for a confirmation first, then those whose attempt is still running,
    /// so that its result finds a recent one; within each, the least recently attempted first, so
    /// that issues whose reads keep failing never crowd out the others. The issue must still be
    /// open, labelled and the planned issue by the bot with the marker. An issue that ended ends
    /// its row, as reconciliation does, which retires the task; one that is no longer ArtiDezi's
    /// is confirmed as such, which retires it too. A failed read is recorded with its time and
    /// error and backs off; the task keeps waiting, and maintenance hands it to a person once
    /// reads failed for [`crate::fix_tasks::FIX_CONFIRMATION_ESCALATION`].
    pub(crate) fn confirm_fix_issues(
        &self,
        now: Timestamp,
        errors: &mut Vec<String>,
    ) -> Result<()> {
        let db = &self.state.db;
        let mut due = Vec::new();
        for row in db.improvement_issues_with_fixes()? {
            if row.state != ImprovementIssueState::Open || row.issue_number.is_none() {
                continue;
            }
            let Some(task_id) = &row.fix_task_id else {
                continue;
            };
            // On another instance the row's number names another issue: nothing is read there
            // and nothing confirmed, so the task's effects wait.
            let forge = match self.row_forge(&row)? {
                Guarded::Same(forge) => forge,
                Guarded::Other(reason) => {
                    self.leave_for_instance(&row, &reason, false, now)?;
                    continue;
                }
            };
            let task = db.get_task(task_id)?;
            let running = match task.state {
                TaskState::WaitingToRetry => false,
                TaskState::Working => true,
                _ => continue,
            };
            let Some(attempt) = db.latest_attempt(task_id)? else {
                continue;
            };
            if db
                .fix_confirmation(&row.finding_id)?
                .is_some_and(|(confirmation, read_at)| {
                    confirmation.task_id == task.id
                        && confirmation.attempt_id == attempt.id
                        && read_at > now - CONFIRMATION_REFRESH
                        && read_at <= now
                })
            {
                continue;
            }
            let previous = db
                .fix_confirmation_attempt(&row.finding_id)?
                .filter(|previous| previous.task_id == task.id);
            // Backing off after a failure; a clock stepped back does not stretch the wait.
            if previous
                .as_ref()
                .and_then(|previous| previous.next_at)
                .is_some_and(|next| next > now && next <= now + CONFIRMATION_BACKOFF_MAX)
            {
                continue;
            }
            due.push(DueConfirmation {
                forge,
                row,
                task_id: task.id,
                attempt_id: attempt.id,
                running,
                previous,
            });
        }
        due.sort_by_key(|due| {
            (
                due.running,
                due.previous.as_ref().map(|previous| previous.at),
            )
        });
        for due in due.into_iter().take(CONFIRMATIONS_PER_PASS) {
            if self.stopped() {
                errors.push(self.stop_reason().into());
                return Ok(());
            }
            let row = &due.row;
            let confirmation = FixConfirmation {
                task_id: due.task_id.clone(),
                attempt_id: due.attempt_id.clone(),
                foreign: None,
            };
            let error = match self.confirm_fix_issue(&due.forge, row, confirmation, now) {
                Ok(()) => continue,
                Err(error @ OrchestratorError::Store(_)) => return Err(error),
                Err(error) => error,
            };
            errors.push(format!("issue of {}: {error}", row.finding_id));
            // A pause says nothing about the issue. Running out of the pass's deadline during the
            // confirmation, which started in time, does: a forge too slow for every pass backs off
            // and escalates like one that fails, and does not stay first in line.
            let stopped = self.stopped();
            let timed_out = matches!(
                error,
                OrchestratorError::Forge(artidezi_forge::ForgeError::DeadlineExceeded)
            ) && !self.seen_paused();
            if !stopped || timed_out {
                let previous = due.previous.filter(|previous| previous.failures > 0);
                let failures = previous.as_ref().map_or(0, |previous| previous.failures) + 1;
                db.record_fix_confirmation_failure(
                    &row.finding_id,
                    &FixConfirmationAttempt {
                        task_id: due.task_id,
                        at: now,
                        failing_since: Some(
                            previous
                                .and_then(|previous| previous.failing_since)
                                .unwrap_or(now),
                        ),
                        failures,
                        error: Some(error.to_string()),
                        next_at: Some(now + confirmation_backoff(failures)),
                    },
                )?;
            }
            if stopped {
                errors.push(self.stop_reason().into());
                return Ok(());
            }
        }
        Ok(())
    }

    fn confirm_fix_issue(
        &self,
        forge: &FrozenForge<'_>,
        row: &ImprovementIssue,
        mut confirmation: FixConfirmation,
        now: Timestamp,
    ) -> Result<()> {
        let db = &self.state.db;
        let number = row
            .issue_number
            .ok_or_else(|| invalid("the row has no issue"))?;
        let task = db.get_task(&confirmation.task_id)?;
        let fix = crate::fix_tasks::fix_of(&task)?.ok_or_else(|| invalid("not a fix task"))?;
        let label = self
            .state
            .config
            .projects
            .get(&row.project)
            .and_then(|project| project.improvements.as_ref())
            .map_or(fix.label, |improvements| improvements.label.clone());
        let bot_login = self
            .state
            .config
            .forges
            .get(&row.forge)
            .map(|forge| forge.bot_login.clone())
            .ok_or_else(|| invalid("the forge is no longer configured"))?;
        let lookup = forge.client()?.get_issue(&row.remote, number)?;
        // Forges also answer "not found" when the repository's issues are not readable: an issue
        // counts as gone only when a listing of the same repository succeeds.
        if matches!(lookup, artidezi_forge::IssueLookup::Gone) {
            forge
                .client()?
                .list_open_issues_with_label(&row.remote, &label)?;
        }
        match standing(row, lookup, &label, &bot_login)? {
            IssueStanding::Ended(change) => {
                db.change_improvement_issue(
                    &row.finding_id,
                    ImprovementIssueState::Open,
                    &change,
                    now,
                )?;
                return Ok(());
            }
            IssueStanding::Foreign(reason) => confirmation.foreign = Some(reason),
            IssueStanding::Current => {}
        }
        db.store_fix_confirmation(&row.finding_id, &confirmation, now)?;
        Ok(())
    }
}

impl Pass<'_> {
    /// Reconciles the project's rows whose issue is not known to be closed, report-only and
    /// declined ones included. A failed listing leaves its repository's rows for the next check;
    /// an issue that is inaccessible keeps its row's state, noted on the row.
    fn reconcile_issues(
        &self,
        project: &str,
        now: Timestamp,
        errors: &mut Vec<String>,
    ) -> Result<()> {
        let db = &self.state.db;
        let Some(label) = self
            .state
            .config
            .projects
            .get(project)
            .and_then(|project| project.improvements.as_ref())
            .map(|improvements| improvements.label.clone())
        else {
            return Ok(());
        };
        // The rows of each repository, with the forge of their instance: all rows granted one
        // are of the instance configured now.
        let mut repositories: std::collections::BTreeMap<
            (String, String),
            (FrozenForge<'_>, Vec<ImprovementIssue>),
        > = Default::default();
        for row in db.open_improvement_issues()? {
            if row.project != project {
                continue;
            }
            // On another instance the row's number names another issue, or none: nothing is
            // read there, and the row keeps its state.
            let forge = match self.row_forge(&row)? {
                Guarded::Same(forge) => forge,
                Guarded::Other(reason) => {
                    self.leave_for_instance(&row, &reason, false, now)?;
                    continue;
                }
            };
            repositories
                .entry((row.forge.clone(), row.remote.to_lowercase()))
                .or_insert_with(|| (forge, Vec::new()))
                .1
                .push(row);
        }
        for ((forge_name, _), (forge, rows)) in repositories {
            if self.stopped() {
                return Ok(());
            }
            let remote = rows[0].remote.clone();
            let bot_login = self
                .state
                .config
                .forges
                .get(&forge_name)
                .map(|forge| forge.bot_login.clone())
                .unwrap_or_default();
            let listed: BTreeSet<u64> = match forge
                .client()
                .and_then(|client| Ok(client.list_open_issues_with_label(&remote, &label)?))
            {
                Ok(issues) => issues.into_iter().map(|issue| issue.number).collect(),
                Err(error @ OrchestratorError::Store(_)) => return Err(error),
                Err(error) => {
                    errors.push(format!("issue listing of {remote}: {error}"));
                    continue;
                }
            };
            for row in rows {
                if self.stopped() {
                    return Ok(());
                }
                // Maintenance may have changed the row since it was listed. A row with a queued
                // close is the close's to finish, which counts any closure as its receipt.
                let Some(row) = db.get_improvement_issue(&row.finding_id)?.filter(|row| {
                    row.state == ImprovementIssueState::Open && row.close_comment.is_none()
                }) else {
                    continue;
                };
                let number = row.issue_number.unwrap_or_default();
                if listed.contains(&number) {
                    db.observe_improvement_issue(&row.finding_id, None, now)?;
                    continue;
                }
                let lookup = forge
                    .client()
                    .and_then(|client| Ok(client.get_issue(&remote, number)?))
                    .and_then(|lookup| standing(&row, lookup, &label, &bot_login));
                match lookup {
                    Ok(IssueStanding::Current) => {
                        db.observe_improvement_issue(&row.finding_id, None, now)?;
                    }
                    Ok(IssueStanding::Ended(change)) => {
                        db.change_improvement_issue(
                            &row.finding_id,
                            ImprovementIssueState::Open,
                            &change,
                            now,
                        )?;
                    }
                    Ok(IssueStanding::Foreign(reason)) => {
                        db.observe_improvement_issue(&row.finding_id, Some(&reason), now)?;
                    }
                    Err(error @ OrchestratorError::Store(_)) => return Err(error),
                    Err(error) if self.stopped() => {
                        errors.push(format!("issue #{number} of {remote}: {error}"));
                        return Ok(());
                    }
                    // Inaccessible, or the read failed: the row keeps its state until a later read.
                    Err(error) => {
                        let note = format!("the issue could not be read: {error}");
                        db.observe_improvement_issue(&row.finding_id, Some(&note), now)?;
                    }
                }
            }
        }
        Ok(())
    }
}
