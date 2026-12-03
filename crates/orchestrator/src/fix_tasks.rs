// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Fix tasks: one task per improvement issue ArtiDezi opened in a `read_write` repository, which
//! publishes a PR that closes the issue. The controller side, on its ordinary paths: admission in
//! batches during maintenance, task creation and publication. Forge reads and writes that only
//! concern the issues themselves belong to [`crate::ImprovementReporter`].

use std::fmt::Write as _;

use artidezi_config::ResolvedProjectPolicy;
use artidezi_config::model::{DeliveryMode, Effects};
use artidezi_config::resolve::{ImprovementFix, TaskSelection};
use artidezi_contract::common::{Outcome, RepositoryAccess};
use artidezi_contract::improvements::Finding;
use artidezi_contract::result::AgentResult;
use artidezi_contract::time::Timestamp;
use artidezi_forge::{IssueLookup, IssueState};
use artidezi_store::model::*;
use artidezi_store::new_id;

use crate::improvement_issues::{Pass, finding_marker, stored_finding};
use crate::improvements::standalone_marker;
use crate::source_publish::{evidence_details, limited, plain_note};
use crate::{Orchestrator, OrchestratorError, Result};

/// Comments of the issue a fix task sees, the latest ones.
const ISSUE_COMMENTS: usize = 20;
/// Bounds of the issue text a fix task sees, in bytes.
const ISSUE_BODY_BYTES: usize = 16 * 1024;
const ISSUE_COMMENT_BYTES: usize = 4 * 1024;

fn invalid(message: impl Into<String>) -> OrchestratorError {
    OrchestratorError::Invalid(message.into())
}

/// At most `limit` bytes of `text`, cut at a character boundary, with a note when cut.
fn bounded(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[… {} more bytes omitted]",
        &text[..end],
        text.len() - end
    )
}

/// The fix a task's frozen policy names, if it is a fix task.
pub(crate) fn fix_of(task: &Task) -> Result<Option<ImprovementFix>> {
    if task.kind != TaskKind::Improvement {
        return Ok(None);
    }
    let policy: ResolvedProjectPolicy =
        serde_json::from_str(&task.policy_snapshot).map_err(|e| invalid(e.to_string()))?;
    policy
        .improvement_fix
        .map(Some)
        .ok_or_else(|| invalid("the fix task does not name its issue"))
}

/// The fix PR's title: `Fix #<n>: <issue title>`, bounded to fit Forgejo's byte limit and without
/// mentions.
pub(crate) fn fix_title(fix: &ImprovementFix) -> String {
    const MAX_BYTES: usize = 250;
    let title = format!("Fix #{}: {}", fix.issue_number, fix.issue_title.trim())
        .replace(['\n', '\r'], " ")
        .replace('@', "@\u{200b}");
    if title.len() <= MAX_BYTES {
        return title;
    }
    let mut end = MAX_BYTES - '…'.len_utf8();
    while !title.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &title[..end])
}

/// The fix PR's body: the closing keyword, the agent's summary and evidence, and the request for
/// a person's review.
pub(crate) fn fix_body(
    fix: &ImprovementFix,
    task: &Task,
    attempt: &Attempt,
    result: &AgentResult,
    repository: &artidezi_config::ResolvedRepository,
) -> String {
    let mut body = format!(
        "Fixes #{}.\n\n{}\n\n",
        fix.issue_number,
        limited(&result.summary, 10_000)
    );
    if let Some(hint) = &result.risk_hint {
        writeln!(
            body,
            "**Agent's risk hint (advisory, not verified):** {:?}. {}\n",
            hint.level,
            plain_note(&hint.rationale)
        )
        .unwrap();
    }
    let evidence = evidence_details(&result.evidence, repository);
    if !evidence.is_empty() {
        writeln!(body, "{evidence}").unwrap();
    }
    write!(
        body,
        "Human review and merge are required.\n\n---\nArtiDezi task `{}`, attempt {} (`{}`). Revisions replace this branch; every attempt stays in ArtiDezi's audit log.",
        task.id, attempt.number, attempt.id
    )
    .unwrap();
    body
}

/// What a fresh read of a fix task's issue shows.
pub(crate) enum IssueStanding {
    /// Still open, labelled and the planned issue by the bot with the marker.
    Current,
    /// The issue ended: the row ends with this change.
    Ended(ImprovementIssueChange),
    /// The issue no longer is the one ArtiDezi opened for the row.
    Foreign(String),
}

/// How a row ends after a read that found its issue closed, unlabelled or gone.
pub(crate) fn issue_ended(
    state: ImprovementIssueState,
    payload: serde_json::Value,
) -> ImprovementIssueChange {
    let event = match state {
        ImprovementIssueState::Closed => "improvement.issue_closed",
        ImprovementIssueState::Unlabelled => "improvement.issue_unlabelled",
        _ => "improvement.issue_gone",
    };
    ImprovementIssueChange {
        state,
        issue: None,
        retry_count: Some(0),
        next_attempt_at: None,
        event: event.into(),
        payload,
    }
}

/// What a read of one issue shows about a row, given the current label and bot login.
pub(crate) fn standing(
    row: &ImprovementIssue,
    lookup: IssueLookup,
    label: &str,
    bot_login: &str,
) -> Result<IssueStanding> {
    let number = row.issue_number.unwrap_or_default();
    match lookup {
        IssueLookup::Found(issue) => match issue.state {
            IssueState::Closed { at } => Ok(IssueStanding::Ended(issue_ended(
                ImprovementIssueState::Closed,
                serde_json::json!({"issue": number, "closed_at": at}),
            ))),
            IssueState::Open if !issue.has_label(label) => Ok(IssueStanding::Ended(issue_ended(
                ImprovementIssueState::Unlabelled,
                serde_json::json!({"issue": number, "label": label}),
            ))),
            IssueState::Open
                if !issue.author.login.eq_ignore_ascii_case(bot_login)
                    || standalone_marker(&issue.body)
                        != Some(finding_marker(&row.finding_id).as_str()) =>
            {
                Ok(IssueStanding::Foreign(format!(
                    "#{number} no longer carries ArtiDezi's marker for this finding"
                )))
            }
            IssueState::Open => Ok(IssueStanding::Current),
        },
        IssueLookup::Gone => Ok(IssueStanding::Ended(issue_ended(
            ImprovementIssueState::Gone,
            serde_json::json!({"issue": number}),
        ))),
        IssueLookup::Inaccessible(reason) => Err(OrchestratorError::Forge(
            artidezi_forge::ForgeError::Temporary(format!("#{number} is inaccessible: {reason}")),
        )),
    }
}

impl Orchestrator {
    /// Admits waiting fix rows in batches, per project, into the free fix slots. A batch is the
    /// waiting rows of one assessment that settled together; it is admitted whole when it fits,
    /// or, when no slot is taken at all, as many of its rows as there are slots. A later batch
    /// never starts before an earlier one. Returns the created tasks and problems.
    pub(crate) fn admit_fix_tasks_at(&mut self, now: Timestamp) -> (Vec<String>, Vec<String>) {
        let mut admitted = Vec::new();
        let mut errors = Vec::new();
        let projects: Vec<(String, u32)> = self
            .config
            .projects
            .iter()
            .filter(|(_, project)| {
                project.effects.publish_adaptation_merge_requests
                    && !project.improvement_issue_write_repositories().is_empty()
            })
            .filter_map(|(name, project)| {
                Some((
                    name.clone(),
                    project.improvements.as_ref()?.max_open_fix_prs,
                ))
            })
            .collect();
        for (project, slots) in projects {
            if let Err(error) = self.admit_project_fixes(&project, slots, now, &mut admitted) {
                errors.push(format!("fix admission in {project}: {error}"));
            }
        }
        (admitted, errors)
    }

    fn admit_project_fixes(
        &mut self,
        project: &str,
        slots: u32,
        now: Timestamp,
        admitted: &mut Vec<String>,
    ) -> Result<()> {
        loop {
            let taken = self.db.fix_slots_taken(project)?;
            let waiting = self.db.waiting_fix_rows(project)?;
            let Some(first) = waiting.first() else {
                return Ok(());
            };
            let batch: Vec<&ImprovementIssue> = waiting
                .iter()
                .take_while(|row| {
                    row.task_id == first.task_id && row.fix_queued_at == first.fix_queued_at
                })
                .collect();
            let free = slots.saturating_sub(taken) as usize;
            let rows = if batch.len() <= free {
                &batch[..]
            } else if taken == 0 {
                &batch[..slots as usize]
            } else {
                return Ok(());
            };
            let mut prepared = Vec::with_capacity(rows.len());
            for row in rows {
                if let Some((task, attempt)) = self.prepare_fix_task(row, now)? {
                    prepared.push((row.finding_id.clone(), task, attempt));
                }
            }
            if prepared.is_empty() || !self.db.admit_fix_batch(&prepared)? {
                // Rows whose issue ended wait for reconciliation to end them.
                return Ok(());
            }
            admitted.extend(prepared.into_iter().map(|(_, task, _)| task.id));
        }
    }

    /// The task and first attempt that fix a row, or `None` when its issue is no longer the one
    /// ArtiDezi opened for it, open and labelled.
    fn prepare_fix_task(
        &mut self,
        row: &ImprovementIssue,
        now: Timestamp,
    ) -> Result<Option<(Task, Attempt)>> {
        let number = row
            .issue_number
            .ok_or_else(|| invalid("the row has no issue"))?;
        let project = self
            .config
            .projects
            .get(&row.project)
            .ok_or_else(|| invalid("the project is no longer configured"))?;
        let label = project
            .improvements
            .as_ref()
            .map(|improvements| improvements.label.clone())
            .ok_or_else(|| invalid("the project no longer has improvements"))?;
        let bot_login = self
            .config
            .forges
            .get(&row.forge)
            .map(|forge| forge.bot_login.clone())
            .ok_or_else(|| invalid("the forge is no longer configured"))?;
        let client = self.improvement_forge(&row.forge)?;
        let lookup = client.get_issue(&row.remote, number)?;
        let IssueLookup::Found(issue) = &lookup else {
            return Ok(None);
        };
        let issue = issue.clone();
        if !matches!(
            standing(row, lookup, &label, &bot_login)?,
            IssueStanding::Current
        ) {
            return Ok(None);
        }
        let comments = client.list_issue_comments(&row.remote, number, None)?;
        drop(client);

        let assessment = self.db.get_task(&row.task_id)?;
        let assessed: ResolvedProjectPolicy = serde_json::from_str(&assessment.policy_snapshot)
            .map_err(|e| invalid(e.to_string()))?;
        let Finding::New(finding) = stored_finding(&self.db, &self.artifacts, row)? else {
            return Err(invalid("only new findings have issues to fix"));
        };
        let assessed_job = self.load_job(&self.db.get_attempt(&row.attempt_id)?)?;
        let found = Pass::found(&assessed, &assessed_job, &row.repository_id)?;

        let mut policy = self.config.resolve_project(
            &row.project,
            &TaskSelection::default(),
            vec![
                Outcome::Proposal,
                Outcome::ApproveUntouched,
                Outcome::NeedsHuman,
                Outcome::Failed,
            ],
        )?;
        if !policy
            .repositories
            .get(&row.repository_id)
            .is_some_and(|repository| {
                repository.access == RepositoryAccess::ReadWrite
                    && repository.forge == row.forge
                    && repository.remote.eq_ignore_ascii_case(&row.remote)
            })
        {
            return Err(invalid("the issue's repository is no longer read_write"));
        }
        for (id, repository) in &mut policy.repositories {
            if *id != row.repository_id {
                repository.access = RepositoryAccess::ReadOnly;
            }
            repository.tagging = None;
        }
        policy.delivery_mode = DeliveryMode::MergeRequest;
        policy.effects = Effects {
            merge_source_merge_request_on_safe_verdict: false,
            publish_adaptation_merge_requests: true,
            merge_adaptation_merge_requests: false,
            allow_manual_github_publication: false,
        };
        policy.improvements = None;
        let fix = ImprovementFix {
            finding_id: row.finding_id.clone(),
            assessment_task_id: row.task_id.clone(),
            repository_id: row.repository_id.clone(),
            issue_number: number,
            issue_url: issue.url.clone(),
            issue_title: issue.title.clone(),
            label,
            landed: row.gate == Some(FixGate::Landed),
        };
        policy.improvement_fix = Some(fix.clone());

        let mut instructions = format!(
            "Fix issue #{number} in repository `{}`.\n\n\
             ## Finding recorded by ArtiDezi\n\n\
             Found while assessing {} at `{}`.\n\n\
             Title: {}\n\nWhat:\n{}\n\nWhy it matters:\n{}\n\nWhere (as of `{}`):\n",
            row.repository_id,
            found.source.url.trim(),
            found.source.input.commit,
            finding.title,
            finding.what,
            finding.why,
            found.commit,
        );
        for anchor in &finding.locations {
            match anchor.line {
                Some(line) => writeln!(instructions, "- {}:{line}: {}", anchor.path, anchor.anchor),
                None => writeln!(instructions, "- {}: {}", anchor.path, anchor.anchor),
            }
            .unwrap();
        }
        write!(
            instructions,
            "\nSuggested fix:\n{}\n\n## Issue #{number} as it stands now\n\nTitle: {}\n\nBody:\n{}\n",
            finding.suggested_fix,
            issue.title,
            bounded(&issue.body, ISSUE_BODY_BYTES),
        )
        .unwrap();
        let latest = comments.len().saturating_sub(ISSUE_COMMENTS);
        if comments.len() > latest {
            writeln!(
                instructions,
                "\nLatest comments, oldest first ({} of {}):",
                comments.len() - latest,
                comments.len()
            )
            .unwrap();
            for comment in &comments[latest..] {
                writeln!(
                    instructions,
                    "\n{} at {}:\n{}",
                    comment.author.login,
                    comment.created_at,
                    bounded(&comment.body, ISSUE_COMMENT_BYTES)
                )
                .unwrap();
            }
        }

        let mut task = Task {
            id: new_id("tsk"),
            number: 0,
            project: row.project.clone(),
            kind: TaskKind::Improvement,
            created_at: now,
            updated_at: now,
            created_by: "improvements".into(),
            instructions,
            delivery_mode: DeliveryMode::MergeRequest,
            agent_profile: policy.agent_profile_name.clone(),
            policy_snapshot: serde_json::to_string(&policy).map_err(|e| invalid(e.to_string()))?,
            policy_digest: policy.digest(),
            state: TaskState::Working,
            repositories: vec![],
        };
        task.repositories = self.resolve_bases(&policy)?;
        let (attempt, _) = self.build_attempt(&task, &policy, 1, None)?;
        Ok(Some((task, attempt)))
    }

    /// Whether current configuration still lets this fix task publish: the project still has
    /// improvements with a publishing assessment for the repository, permits publishing changes,
    /// and the repository and its forge are the frozen ones.
    pub(crate) fn require_fix_authority(&self, task: &Task) -> Result<()> {
        let fix = fix_of(task)?.ok_or_else(|| invalid("not a fix task"))?;
        let policy: ResolvedProjectPolicy =
            serde_json::from_str(&task.policy_snapshot).map_err(|e| invalid(e.to_string()))?;
        let frozen = policy
            .repositories
            .get(&fix.repository_id)
            .ok_or_else(|| invalid("the fix's repository is not in its policy"))?;
        let permitted = self
            .config
            .projects
            .get(&task.project)
            .is_some_and(|project| {
                project.effects.publish_adaptation_merge_requests
                    && project
                        .improvement_issue_write_repositories()
                        .contains(fix.repository_id.as_str())
                    && project
                        .repositories
                        .get(&fix.repository_id)
                        .is_some_and(|current| {
                            current.forge == frozen.forge
                                && current.remote == frozen.remote
                                && current.branch == frozen.branch
                                && current.agent_access == RepositoryAccess::ReadWrite
                                && current.allowed_paths == frozen.allowed_paths
                        })
                    && self.config.forges.get(&frozen.forge).is_some_and(|forge| {
                        forge.provider == frozen.forge_provider
                            && frozen
                                .forge_api_base_url
                                .as_ref()
                                .is_none_or(|url| *url == forge.api_base_url)
                            && frozen
                                .forge_bot_login
                                .as_ref()
                                .is_none_or(|login| *login == forge.bot_login)
                    })
            });
        if permitted {
            Ok(())
        } else {
            Err(OrchestratorError::Invalid(
                "current configuration no longer permits this fix".into(),
            ))
        }
    }

    /// Rereads a fix task's issue before an effect on its behalf. Uses the improvement lane.
    pub(crate) fn fix_issue_standing(
        &self,
        task: &Task,
        row: &ImprovementIssue,
    ) -> Result<IssueStanding> {
        let fix = fix_of(task)?.ok_or_else(|| invalid("not a fix task"))?;
        let label = self
            .config
            .projects
            .get(&task.project)
            .and_then(|project| project.improvements.as_ref())
            .map_or(fix.label.clone(), |improvements| improvements.label.clone());
        let bot_login = self
            .config
            .forges
            .get(&row.forge)
            .map(|forge| forge.bot_login.clone())
            .ok_or_else(|| invalid("the forge is no longer configured"))?;
        let client = self.improvement_forge(&row.forge)?;
        let lookup = client.get_issue(&row.remote, fix.issue_number)?;
        // Forges also answer "not found" when the repository's issues are not readable: an issue
        // counts as gone only when a listing of the same repository succeeds.
        if matches!(lookup, IssueLookup::Gone) {
            client.list_open_issues_with_label(&row.remote, &label)?;
        }
        standing(row, lookup, &label, &bot_login)
    }

    /// Applies a fix task's accepted outcome. Effects on the issue's behalf first reread the
    /// issue; one that ended retires the task instead.
    pub(crate) fn apply_fix_outcome(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        job: &artidezi_contract::Job,
        record: &artidezi_contract::attempt::AttemptRecord,
        result: &AgentResult,
    ) -> Result<()> {
        match result.outcome {
            Outcome::Proposal => {
                self.require_fix_authority(task)?;
                if self.retire_for_issue(task)? {
                    return Ok(());
                }
                self.publish_proposal(task, attempt, job, record, result)
            }
            Outcome::ApproveUntouched => self.needs_human(
                task,
                attempt,
                "the fix answered that the issue no longer applies; closing it is not wired yet",
            ),
            Outcome::NeedsHuman => self.hold_for_person(
                task,
                attempt,
                HoldReason::Question,
                "agent asked for human input",
            ),
            Outcome::RetryLater => self.needs_human(
                task,
                attempt,
                "retry_later applies to incoming changes only",
            ),
            Outcome::Failed => self.hold_for_person(
                task,
                attempt,
                HoldReason::FailedRun,
                "agent reported failure",
            ),
        }
    }

    /// Rereads the fix task's issue and, when it ended or is no longer ArtiDezi's, ends the row
    /// accordingly and retires the task. Returns whether it retired the task.
    pub(crate) fn retire_for_issue(&mut self, task: &Task) -> Result<bool> {
        let row = self
            .db
            .fix_row_of(&task.id)?
            .ok_or_else(|| invalid("the fix task's row is gone"))?;
        let reason = match self.fix_issue_standing(task, &row)? {
            IssueStanding::Current => return Ok(false),
            IssueStanding::Ended(change) => {
                let reason = change.event.clone();
                self.db.change_improvement_issue(
                    &row.finding_id,
                    ImprovementIssueState::Open,
                    &change,
                    Timestamp::now(),
                )?;
                reason
            }
            IssueStanding::Foreign(reason) => reason,
        };
        self.retire_fix_task(task, &reason)?;
        Ok(true)
    }

    /// Retires a fix task that is not terminal: cancels its queued or leased attempt, which revokes
    /// the lease so a result arriving later is never published, and closes the task.
    pub(crate) fn retire_fix_task(&mut self, task: &Task, reason: &str) -> Result<()> {
        let task = self.db.get_task(&task.id)?;
        if task.state.is_terminal() {
            return Ok(());
        }
        if let Some(latest) = self.db.latest_attempt(&task.id)?
            && !latest.state.is_terminal()
        {
            self.db.cancel_attempt(&latest.id, "orchestrator")?;
        }
        self.db.record_event(
            Some(&task.id),
            None,
            "orchestrator",
            "fix.retired",
            serde_json::json!({"reason": reason}),
        )?;
        self.db
            .set_task_state(&task.id, TaskState::Closed, "orchestrator")?;
        Ok(())
    }
}
