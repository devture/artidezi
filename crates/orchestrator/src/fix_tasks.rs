// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Fix tasks: one task per improvement issue ArtiDezi opened in a `read_write` repository, which
//! publishes a PR that closes the issue. The controller side, on its ordinary paths: admission in
//! batches during maintenance, task creation and publication. Forge reads and writes that only
//! concern the issues themselves belong to [`crate::ImprovementReporter`].

use std::fmt::Write as _;

use artidezi_config::ResolvedProjectPolicy;
use artidezi_config::model::{DeliveryMode, Effects, same_bot_login};
use artidezi_config::resolve::{ImprovementFix, TaskSelection};
use artidezi_contract::attempt::AttemptRecord;
use artidezi_contract::common::{Outcome, RepositoryAccess};
use artidezi_contract::improvements::Finding;
use artidezi_contract::result::AgentResult;
use artidezi_contract::time::{SignedDuration, Timestamp};
use artidezi_forge::{Issue, IssueLookup, IssueState, LatestIssueComments};
use artidezi_store::model::*;
use artidezi_store::new_id;

use crate::improvement_issues::{Pass, finding_marker, stored_finding};
use crate::improvements::standalone_marker;
use crate::source_publish::{evidence_details, limited, markdown_prose, plain_note};
use crate::{Orchestrator, OrchestratorError, Result};
use artidezi_contract::common::CommitSha;
use artidezi_contract::improvements::TEXT_MAX_BYTES;
use artidezi_forge::{ExpectedProposal, MergeRequestState as RemoteState};

/// Comments of the issue a fix task sees, the latest ones.
pub(crate) const ISSUE_COMMENTS: usize = 20;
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

/// What a fix task sees of its issue: its title, the start of its body and its latest comments,
/// bounded.
pub(crate) fn fix_context(issue: &Issue, comments: LatestIssueComments) -> FixContext {
    FixContext {
        url: issue.url.clone(),
        title: issue.title.clone(),
        body: bounded(&issue.body, ISSUE_BODY_BYTES),
        total_comments: comments.total,
        comments: comments
            .comments
            .into_iter()
            .rev()
            .take(ISSUE_COMMENTS)
            .rev()
            .map(|comment| FixContextComment {
                author: comment.author.login,
                created_at: comment.created_at,
                body: bounded(&comment.body, ISSUE_COMMENT_BYTES),
            })
            .collect(),
        foreign: None,
    }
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
                if !same_bot_login(&issue.author.login, bot_login)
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

/// How old the reporter's confirmation of a fix task's issue may be when an effect on the issue's
/// behalf relies on it.
pub(crate) const FIX_CONFIRMATION_MAX_AGE: SignedDuration = SignedDuration::from_mins(10);

/// The message of the hold under which a fix task's accepted result waits for the reporter to
/// confirm its issue.
pub(crate) const AWAITING_CONFIRMATION: &str =
    "waiting for a fresh read of the fix's issue by the improvement reporting job";

/// How soon a fix task waiting for its issue's confirmation is looked at again; it resumes only
/// once a confirmation exists.
const CONFIRMATION_POLL: SignedDuration = SignedDuration::from_secs(30);

/// How long the reporter's reads of a fix's issue may keep failing while its accepted result
/// waits for a confirmation before the task is handed to a person.
pub(crate) const FIX_CONFIRMATION_ESCALATION: SignedDuration = SignedDuration::from_hours(3);

/// The event recorded when a fix's confirmation is handed to a person.
const CONFIRMATION_ESCALATED: &str = "fix.confirmation_escalated";

/// The reason a row's ended state gives for retiring its fix task.
fn ended_reason(state: ImprovementIssueState) -> String {
    issue_ended(state, serde_json::Value::Null).event
}

/// How long a stored read of an issue may be when admission builds a fix task from it.
pub(crate) const FIX_CONTEXT_MAX_AGE: SignedDuration = SignedDuration::from_mins(30);

/// Projects whose current configuration admits fix tasks, with their number of slots: they have
/// improvements with a `publish` assessing handler and permit `publish_adaptation_merge_requests`.
pub(crate) fn fix_projects(config: &artidezi_config::Config) -> Vec<(String, u32)> {
    config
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
        .collect()
}

/// The earliest batch of waiting rows, in [`artidezi_store::Db::waiting_fix_rows`] order: the
/// rows of one assessment that settled together.
pub(crate) fn head_batch(waiting: &[ImprovementIssue]) -> &[ImprovementIssue] {
    let Some(first) = waiting.first() else {
        return &[];
    };
    let len = waiting
        .iter()
        .take_while(|row| row.task_id == first.task_id && row.fix_queued_at == first.fix_queued_at)
        .count();
    &waiting[..len]
}

/// What admission makes of one waiting row.
enum Prepared {
    /// Its task and first attempt, and the time of the issue read they were built from.
    Task(Box<(Task, Attempt)>, Timestamp),
    /// The issue is no longer the one ArtiDezi opened for the row: left out until a person acts.
    Foreign,
    /// No recent enough read of the issue: the batch waits for the reporter's next one.
    Unread,
}

impl Orchestrator {
    /// Admits waiting fix rows in batches, per project, into the free fix slots. A batch is the
    /// waiting rows of one assessment that settled together; it is admitted whole when it fits,
    /// or, when no slot is taken at all, as many of its rows as there are slots. A later batch
    /// never starts before an earlier one. Returns the created tasks and problems.
    ///
    /// Admission sends no issue request: it runs in the serialized controller operation, where a
    /// slow issue forge must not keep worker results and verdicts waiting. The reporting job reads
    /// the issues of each project's earliest batch instead and stores them; a batch waits until
    /// every row has such a read at most [`FIX_CONTEXT_MAX_AGE`] old.
    pub(crate) fn admit_fix_tasks_at(&mut self, now: Timestamp) -> (Vec<String>, Vec<String>) {
        let mut admitted = Vec::new();
        let mut errors = Vec::new();
        for (project, slots) in fix_projects(&self.config) {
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
            let batch = head_batch(&waiting);
            if batch.is_empty() {
                return Ok(());
            }
            let free = slots.saturating_sub(taken) as usize;
            let rows = if batch.len() <= free {
                batch
            } else if taken == 0 {
                &batch[..slots as usize]
            } else {
                return Ok(());
            };
            let mut prepared = Vec::with_capacity(rows.len());
            for row in rows {
                match self.prepare_fix_task(row, now)? {
                    Prepared::Task(built, read_at) => {
                        let (task, attempt) = *built;
                        prepared.push((row.finding_id.clone(), task, attempt, read_at));
                    }
                    Prepared::Foreign => {}
                    Prepared::Unread => return Ok(()),
                }
            }
            if prepared.is_empty() || !self.db.admit_fix_batch(&prepared)? {
                // Rows whose issue is no longer ArtiDezi's wait for a person; a row that changed
                // since its read waits for the next one.
                return Ok(());
            }
            admitted.extend(prepared.into_iter().map(|(_, task, ..)| task.id));
        }
    }

    /// The task and first attempt that fix a row, built from the reporter's stored read of its
    /// issue. Sends no issue request.
    fn prepare_fix_task(&mut self, row: &ImprovementIssue, now: Timestamp) -> Result<Prepared> {
        // On another instance the row's number names another issue, and a stored read may predate
        // the change: the row is left out until the forge points at its instance again.
        if self.row_instance_changed(row)?.is_some() {
            return Ok(Prepared::Foreign);
        }
        let number = row
            .issue_number
            .ok_or_else(|| invalid("the row has no issue"))?;
        let Some((issue, read_at)) = self.db.fix_context(&row.finding_id)? else {
            return Ok(Prepared::Unread);
        };
        if read_at < now - FIX_CONTEXT_MAX_AGE || read_at > now + FIX_CONTEXT_MAX_AGE {
            return Ok(Prepared::Unread);
        }
        if issue.foreign.is_some() {
            return Ok(Prepared::Foreign);
        }
        let label = self
            .config
            .projects
            .get(&row.project)
            .and_then(|project| project.improvements.as_ref())
            .map(|improvements| improvements.label.clone())
            .ok_or_else(|| invalid("the project no longer has improvements"))?;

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
            issue.body,
        )
        .unwrap();
        if !issue.comments.is_empty() {
            writeln!(
                instructions,
                "\nLatest comments, oldest first ({} of {}):",
                issue.comments.len(),
                issue.total_comments.max(issue.comments.len() as u64)
            )
            .unwrap();
            for comment in &issue.comments {
                writeln!(
                    instructions,
                    "\n{} at {}:\n{}",
                    comment.author, comment.created_at, comment.body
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
        task.repositories =
            self.resolve_bases_with(&policy, |id| self.fix_forge(&task, id)?.required())?;
        let (attempt, _) = self.build_attempt(&task, &policy, 1, None)?;
        Ok(Prepared::Task(Box::new((task, attempt)), read_at))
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
                    // The instance guard's own comparison, so the two never disagree.
                    && crate::instance_guard::instance_changed(
                        &self.config,
                        &policy,
                        &fix.repository_id,
                        &frozen.forge,
                    )
                    .is_none()
            });
        if permitted {
            Ok(())
        } else {
            Err(OrchestratorError::Invalid(
                "current configuration no longer permits this fix".into(),
            ))
        }
    }

    /// Whether a fix task may become live again: it holds its slot, or it gave its slot up when it
    /// came to need a person (see [`artidezi_store::Db::fix_slot_holders`]) and the project has a
    /// free one. It takes that slot like admission, without waiting behind batches that wait for
    /// one, as its row was admitted before them. A task that is not a fix always may.
    pub(crate) fn fix_slot_available(&self, task: &Task) -> Result<bool> {
        if task.kind != TaskKind::Improvement || self.db.fix_task_holds_slot(&task.id)? {
            return Ok(true);
        }
        let Some(slots) = self
            .config
            .projects
            .get(&task.project)
            .and_then(|project| project.improvements.as_ref())
            .map(|improvements| improvements.max_open_fix_prs)
        else {
            return Ok(true);
        };
        Ok(self.db.fix_slots_taken(&task.project)? < slots)
    }

    /// A revision makes a fix task live again: refused while [`Self::fix_slot_available`] says no.
    pub(crate) fn require_fix_slot(&self, task: &Task) -> Result<()> {
        if self.fix_slot_available(task)? {
            Ok(())
        } else {
            Err(invalid(
                "every fix slot of the project is taken by another fix; \
                 revise once one is free",
            ))
        }
    }

    /// The reporter's confirmation of a fix row's issue for this attempt of its fix task, if one is
    /// recent enough to act on: read for this task and attempt, at most
    /// [`FIX_CONFIRMATION_MAX_AGE`] ago. Sends no forge request.
    pub(crate) fn fresh_fix_confirmation(
        &self,
        row: &ImprovementIssue,
        task_id: &str,
        attempt_id: &str,
        now: Timestamp,
    ) -> Result<Option<FixConfirmation>> {
        Ok(self
            .db
            .fix_confirmation(&row.finding_id)?
            .filter(|(confirmation, read_at)| {
                confirmation.task_id == task_id
                    && confirmation.attempt_id == attempt_id
                    && *read_at >= now - FIX_CONFIRMATION_MAX_AGE
                    // Tolerates clock steps like admission's reads do.
                    && *read_at <= now + FIX_CONTEXT_MAX_AGE
            })
            .map(|(confirmation, _)| confirmation))
    }

    /// Whether a fix task that waits for its issue's confirmation can go on: its row ended, or
    /// the reporter confirmed the issue for its latest attempt recently enough. Judged by the
    /// clock the effect itself checks it with.
    pub(crate) fn fix_confirmation_ready(&self, task: &Task) -> Result<bool> {
        let now = Timestamp::now();
        let Some(row) = self.db.fix_row_of(&task.id)? else {
            return Ok(true);
        };
        if row.state != ImprovementIssueState::Open {
            return Ok(true);
        }
        let Some(attempt) = self.db.latest_attempt(&task.id)? else {
            return Ok(true);
        };
        // Rejected results and other outcomes act on nothing on the issue's behalf: they waited
        // only for the fix's instance.
        if attempt.state != AttemptState::Valid
            || !matches!(
                attempt.outcome,
                Some(Outcome::Proposal | Outcome::ApproveUntouched)
            )
        {
            return Ok(true);
        }
        Ok(self
            .fresh_fix_confirmation(&row, &task.id, &attempt.id, now)?
            .is_some())
    }

    /// Why a fix task waiting for its issue's confirmation needs a person, if it does: the
    /// reporter's reads of the issue for this task have kept failing for
    /// [`FIX_CONFIRMATION_ESCALATION`], counted from the later of the first failure in the run and
    /// the task's last escalation, so that a person who resumed it gives it another full interval.
    pub(crate) fn fix_confirmation_overdue(
        &self,
        task: &Task,
        now: Timestamp,
    ) -> Result<Option<String>> {
        let Some(row) = self.db.fix_row_of(&task.id)? else {
            return Ok(None);
        };
        if row.state != ImprovementIssueState::Open {
            return Ok(None);
        }
        let Some(attempt) = self
            .db
            .fix_confirmation_attempt(&row.finding_id)?
            .filter(|attempt| attempt.task_id == task.id)
        else {
            return Ok(None);
        };
        let Some(since) = attempt.failing_since else {
            return Ok(None);
        };
        // Each escalation, and each retry a person asks for after one, gives another interval.
        let restarted = self
            .db
            .list_events(&task.id)?
            .into_iter()
            .filter(|event| {
                event.kind == CONFIRMATION_ESCALATED
                    || (event.kind == "publication.retry_requested"
                        && !crate::holds::AUTOMATIC_ACTORS.contains(&event.actor.as_str()))
            })
            .map(|event| event.at)
            .max();
        let start = restarted.map_or(since, |restarted| restarted.max(since));
        if start > now || now.duration_since(start) < FIX_CONFIRMATION_ESCALATION {
            return Ok(None);
        }
        let number = row.issue_number.unwrap_or_default();
        Ok(Some(format!(
            "the improvement reporting job could not read issue #{number} to confirm the fix \
             since {since} ({} failed reads; last: {})",
            attempt.failures,
            attempt.error.as_deref().unwrap_or("unknown error"),
        )))
    }

    /// Hands a fix task whose issue's confirmation kept failing to a person, with why.
    pub(crate) fn escalate_fix_confirmation(&mut self, task: &Task, reason: &str) -> Result<()> {
        let attempt = self
            .db
            .latest_attempt(&task.id)?
            .ok_or_else(|| invalid("missing attempt"))?;
        let row = self.db.fix_row_of(&task.id)?;
        self.db.record_event(
            Some(&task.id),
            Some(&attempt.id),
            "orchestrator",
            CONFIRMATION_ESCALATED,
            serde_json::json!({
                "finding_id": row.as_ref().map(|row| &row.finding_id),
                "issue": row.as_ref().and_then(|row| row.issue_number),
                "reason": reason,
            }),
        )?;
        self.needs_human(task, &attempt, reason)
    }

    /// Applies a fix task's accepted outcome. Effects on the issue's behalf need the reporter's
    /// fresh confirmation of the issue; one that ended retires the task instead. While the fix's
    /// forge is another instance, every outcome waits like for a confirmation, which the reporter
    /// gives only on the fix's instance, so that the task stays as it is until it points back.
    pub(crate) fn apply_fix_outcome(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        job: &artidezi_contract::Job,
        record: &artidezi_contract::attempt::AttemptRecord,
        result: &AgentResult,
    ) -> Result<()> {
        if self.hold_fix_for_instance(task, attempt)? {
            return Ok(());
        }
        match result.outcome {
            Outcome::Proposal => {
                self.require_fix_authority(task)?;
                if !self.issue_confirmed(task, attempt)? {
                    return Ok(());
                }
                self.publish_proposal(task, attempt, job, record, result)
            }
            Outcome::ApproveUntouched => {
                self.require_fix_authority(task)?;
                if !self.issue_confirmed(task, attempt)? {
                    return Ok(());
                }
                self.no_longer_applies(task, attempt, job, result)
            }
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

    /// Queues one revision of a fix whose only problem is that its verification failed, and says
    /// whether it did. Each fix task gets one: a check that fails again needs a person, as does a
    /// revision that cannot be queued.
    pub(crate) fn revise_failed_fix(&mut self, task: &Task, attempt: &Attempt) -> Result<bool> {
        if task.kind != TaskKind::Improvement
            || task.state.is_terminal()
            || task.state == TaskState::NeedsHuman
            || attempt.outcome != Some(Outcome::Proposal)
        {
            return Ok(false);
        }
        let Some(record) = &attempt.attempt_record else {
            return Ok(false);
        };
        let record: AttemptRecord = match self.artifacts.get_json(record) {
            Ok(record) => record,
            Err(error) => {
                tracing::warn!(attempt = %attempt.id, %error, "rejected record unreadable");
                return Ok(false);
            }
        };
        if !crate::ingest::only_verification_failed(&record, &attempt.validation_problems)
            || self
                .db
                .list_events(&task.id)?
                .iter()
                .any(|event| event.kind == VERIFICATION_REVISION)
        {
            return Ok(false);
        }
        // The event is committed with the revision's attempt, so a crash in between queues no
        // second one.
        let queued = self.request_revision_recording(
            &task.id,
            VERIFICATION_FEEDBACK,
            "orchestrator",
            Some((
                VERIFICATION_REVISION,
                serde_json::json!({"failed_attempt_id": attempt.id, "problems": attempt.validation_problems}),
            )),
        );
        if let Err(error) = queued {
            tracing::warn!(task = %task.id, %error, "could not revise a fix whose verification failed");
            return Ok(false);
        }
        Ok(true)
    }

    /// Lets a fix task's accepted result wait like for its issue's confirmation while the fix's
    /// forge is another instance, and says whether it does; `false` for other tasks. Startup
    /// recovery holds an interrupted delivery so too, instead of scheduling a retry or asking a
    /// person: either would use up or end what the task may do once the forge points back.
    pub(crate) fn hold_fix_for_instance(&mut self, task: &Task, attempt: &Attempt) -> Result<bool> {
        if self.fix_instance_changed(task)?.is_none() {
            return Ok(false);
        }
        let row = self
            .db
            .fix_row_of(&task.id)?
            .ok_or_else(|| invalid("the fix task's row is gone"))?;
        self.await_fix_confirmation(task, attempt, &row)?;
        Ok(true)
    }

    /// Whether an effect on the fix's issue's behalf may go ahead, without a forge request: the
    /// improvement reporter confirmed the issue for this attempt recently. Its row having ended,
    /// or the issue no longer being ArtiDezi's, retires the task; without a fresh confirmation the
    /// accepted result waits for one (see [`Self::await_fix_confirmation`]). The reporter reads
    /// the issue under its lane, deadline and pause rules, so a slow issue forge never holds up
    /// the controller operation.
    pub(crate) fn issue_confirmed(&mut self, task: &Task, attempt: &Attempt) -> Result<bool> {
        let row = self
            .db
            .fix_row_of(&task.id)?
            .ok_or_else(|| invalid("the fix task's row is gone"))?;
        let reason = if row.state != ImprovementIssueState::Open {
            ended_reason(row.state)
        } else {
            match self.fresh_fix_confirmation(&row, &task.id, &attempt.id, Timestamp::now())? {
                Some(FixConfirmation {
                    foreign: Some(reason),
                    ..
                }) => reason,
                Some(_) => return Ok(true),
                None => {
                    self.await_fix_confirmation(task, attempt, &row)?;
                    return Ok(false);
                }
            }
        };
        self.retire_fix_task(task, &reason)?;
        Ok(false)
    }

    /// Lets the accepted result wait for the reporter's confirmation of the issue: the task waits
    /// to retry under a delivery hold that uses none of its delivery retries, and maintenance
    /// resumes it once a confirmation exists or the row ended.
    fn await_fix_confirmation(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        row: &ImprovementIssue,
    ) -> Result<()> {
        let mut hold = self.new_hold(task, HoldReason::Delivery, AWAITING_CONFIRMATION)?;
        hold.releases = vec![HoldRelease::Time];
        hold.retries = self.delivery_retries_used(task, attempt)?;
        hold.max_retries = self.delivery_retries(task).max;
        hold.next_at = Some(Timestamp::now() + CONFIRMATION_POLL);
        self.record_hold(
            task,
            attempt,
            TaskState::WaitingToRetry,
            "fix.confirmation_awaited",
            serde_json::json!({"finding_id": row.finding_id, "issue": row.issue_number}),
            &hold,
        )
    }

    /// Retires a fix task that is not terminal: cancels its queued or leased attempt, which revokes
    /// the lease so a result arriving later is never published, and closes the task.
    ///
    /// Before that, a publication the task planned without a recorded PR is looked up by its
    /// branch, so that a PR whose creation response was lost is closed like any other.
    pub(crate) fn retire_fix_task(&mut self, task: &Task, reason: &str) -> Result<()> {
        let task = self.db.get_task(&task.id)?;
        self.recover_fix_publications(&task)?;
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

/// Where a fix PR stands after ArtiDezi tried to close it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FixClose {
    /// Closed now, or earlier under this task's plan or by someone else.
    Closed,
    Merged,
    /// Not provably the task's own unchanged PR any more: left open for a person.
    Conflict(String),
}

/// What a fix task found for a publication whose creation response was lost.
pub(crate) enum LostCreation {
    /// No such PR: the publication goes on.
    None,
    /// The open PR, now recorded: the publication revises it.
    Open(PublishedMergeRequest),
    /// Merged or closed meanwhile, which is recorded with its outcome: nothing is published.
    Decided,
}

/// The payload of `fix.publication_recovered` for a PR found.
fn recovered(mr: &PublishedMergeRequest, observed_head: &CommitSha) -> serde_json::Value {
    serde_json::json!({"repository": mr.repository_id, "number": mr.number, "url": mr.url, "head": mr.head_commit, "observed_head": observed_head})
}

/// A merged fix PR: the row is fixed for good, and its issue's close is queued while it is open.
fn fix_merged(task: &Task, mr: &PublishedMergeRequest, issue_open: bool) -> FixRowChange {
    FixRowChange {
        fixed: true,
        close_comment: issue_open.then(|| Some(format!("Fixed by {}.", mr.url))),
        ..FixRowChange::event("fix.merged", serde_json::json!({"fix_task": task.id}))
    }
}

/// A fix PR someone closed unmerged: no new fix starts for the row until someone tries again.
fn fix_declined(task: &Task, mr: &PublishedMergeRequest) -> FixRowChange {
    FixRowChange {
        declined: Some(true),
        ..FixRowChange::event(
            "fix.declined",
            serde_json::json!({"fix_task": task.id, "number": mr.number, "url": mr.url}),
        )
    }
}

impl Orchestrator {
    /// "No longer applies": closes the task's own open fix PR, queues the issue's close with the
    /// agent's summary and the base it checked, and finishes the task. The reporting job comments
    /// on and closes the issue, each with a plan and receipt.
    fn no_longer_applies(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        job: &artidezi_contract::Job,
        result: &AgentResult,
    ) -> Result<()> {
        let fix = fix_of(task)?.ok_or_else(|| invalid("not a fix task"))?;
        for mr in self.db.list_merge_requests(&task.id)? {
            if mr.state != MergeRequestState::Open {
                continue;
            }
            match self.close_fix_pr(
                task,
                Some(&attempt.id),
                &mr,
                &format!("Closed because #{} no longer applies.", fix.issue_number),
            )? {
                FixClose::Conflict(reason) => return self.needs_human(task, attempt, &reason),
                // A person merged the fix meanwhile: the row is fixed and the task done.
                FixClose::Merged => return Ok(()),
                FixClose::Closed => {}
            }
        }
        let base = job
            .repositories
            .iter()
            .find(|repository| repository.id.as_str() == fix.repository_id)
            .map(|repository| {
                repository
                    .base_commit
                    .as_str()
                    .chars()
                    .take(12)
                    .collect::<String>()
            })
            .unwrap_or_default();
        let comment = format!(
            "ArtiDezi's fix found that this no longer applies as of `{base}`:\n\n{}",
            markdown_prose(&result.summary, TEXT_MAX_BYTES)
        );
        self.request_issue_close(task, &fix, comment, "fix.no_longer_applies")?;
        self.db
            .set_task_state(&task.id, TaskState::Done, "orchestrator")?;
        Ok(())
    }

    /// Queues the close of a fix's issue, with the comment before it.
    fn request_issue_close(
        &mut self,
        task: &Task,
        fix: &ImprovementFix,
        comment: String,
        event: &str,
    ) -> Result<()> {
        self.db.change_fix_row(
            &fix.finding_id,
            Some(&task.id),
            &FixRowChange {
                close_comment: Some(Some(comment)),
                ..FixRowChange::event(event, serde_json::json!({"fix_task": task.id}))
            },
            Timestamp::now(),
        )?;
        Ok(())
    }

    /// Closes a fix task's PR with `comment` under the supersession close's ownership checks: the
    /// bot's open PR from the task's `artidezi/` branch into the configured target at the recorded
    /// head. A durable plan precedes the close, so a retry after a lost response only records it.
    /// The PR's new state is recorded and its branch cleaned up.
    pub(crate) fn close_fix_pr(
        &mut self,
        task: &Task,
        attempt_id: Option<&str>,
        mr: &PublishedMergeRequest,
        comment: &str,
    ) -> Result<FixClose> {
        let policy: ResolvedProjectPolicy =
            serde_json::from_str(&task.policy_snapshot).map_err(|e| invalid(e.to_string()))?;
        let repo = policy
            .repositories
            .get(&mr.repository_id)
            .ok_or_else(|| invalid("the fix PR's repository is not in its policy"))?
            .clone();
        let bot_login = self
            .config
            .forges
            .get(&repo.forge)
            .map(|forge| forge.bot_login.clone())
            .ok_or_else(|| invalid("the forge is no longer configured"))?;
        let info = self
            .fix_forge(task, &mr.repository_id)?
            .required()?
            .get_merge_request(&repo.remote, mr.number)?;
        let head = CommitSha(mr.head_commit.clone());
        let expected = ExpectedProposal {
            number: mr.number,
            source_branch: &mr.source_branch,
            target_branch: &repo.branch,
            head: &head,
        };
        let ours = mr.forge == repo.forge
            && mr.source_branch == format!("artidezi/{}", task.id)
            && same_bot_login(&info.author_login, &bot_login)
            && info.source_branch == mr.source_branch
            && info.target_branch == repo.branch
            && info.head_commit == head;
        let outcome = match info.state {
            RemoteState::Merged => FixClose::Merged,
            RemoteState::Closed => FixClose::Closed,
            RemoteState::Open if !ours => {
                let reason = format!(
                    "{} #{}: the fix PR changed since ArtiDezi published it; leaving it open",
                    mr.repository_id, mr.number
                );
                self.db.record_event(
                    Some(&task.id),
                    attempt_id,
                    "orchestrator",
                    "fix.close_conflict",
                    serde_json::json!({"repository": mr.repository_id, "number": mr.number, "head": mr.head_commit, "observed_head": info.head_commit, "reason": reason}),
                )?;
                return Ok(FixClose::Conflict(reason));
            }
            RemoteState::Open => {
                self.require_repository_write_with_github(&repo, true)?;
                self.db.record_event(
                    Some(&task.id),
                    attempt_id,
                    "orchestrator",
                    "fix.close_planned",
                    serde_json::json!({"repository": mr.repository_id, "number": mr.number, "head": mr.head_commit}),
                )?;
                self.fix_forge(task, &mr.repository_id)?
                    .required()?
                    .close_merge_request(&repo.remote, &expected, comment)?;
                FixClose::Closed
            }
        };
        if outcome == FixClose::Merged {
            // A person merged it meanwhile: the merge counts like any other observed one.
            self.record_fix_merged(task, attempt_id, mr)?;
        } else {
            self.record_fix_pr_state(task, attempt_id, mr, &outcome, None, None)?;
        }
        Ok(outcome)
    }

    /// Records an observed merge of a fix PR with what follows from it, wherever it is observed:
    /// the row is fixed, its issue's close is queued while the row is open, and a fix task that
    /// is not terminal is done. A terminal one, such as a task a person closed or a retired one,
    /// keeps its state.
    pub(crate) fn record_fix_merged(
        &mut self,
        task: &Task,
        attempt_id: Option<&str>,
        mr: &PublishedMergeRequest,
    ) -> Result<()> {
        let issue_open = self
            .db
            .fix_row_of(&task.id)?
            .is_some_and(|row| row.state == ImprovementIssueState::Open);
        let current = self.db.get_task(&task.id)?.state;
        let task_state = (!current.is_terminal()).then_some((TaskState::Done, "orchestrator"));
        self.record_fix_pr_state(
            task,
            attempt_id,
            mr,
            &FixClose::Merged,
            Some(fix_merged(task, mr, issue_open)),
            task_state,
        )
    }

    /// Whether this task planned closing the PR at its recorded head.
    fn fix_close_planned(&self, task: &Task, mr: &PublishedMergeRequest) -> Result<bool> {
        Ok(self.db.list_events(&task.id)?.iter().any(|event| {
            event.kind == "fix.close_planned"
                && event.payload["repository"] == mr.repository_id.as_str()
                && event.payload["number"] == mr.number
        }))
    }

    /// Records a fix PR's observed terminal state, together with the row's change and the task's
    /// new state that follow from it, and for a merge or a close by ArtiDezi cleans up its branch.
    /// The receipt and its outcome are stored in one transaction, so a crash between them never
    /// leaves a terminal receipt that reconciliation would skip with its outcome missing.
    fn record_fix_pr_state(
        &mut self,
        task: &Task,
        attempt_id: Option<&str>,
        mr: &PublishedMergeRequest,
        outcome: &FixClose,
        row: Option<FixRowChange>,
        task_state: Option<(TaskState, &str)>,
    ) -> Result<()> {
        let state = match outcome {
            FixClose::Merged => MergeRequestState::Merged,
            FixClose::Closed => MergeRequestState::Closed,
            FixClose::Conflict(_) => return Ok(()),
        };
        if mr.state == state {
            return Ok(());
        }
        let mut mr = mr.clone();
        mr.state = state;
        mr.updated_at = Timestamp::now();
        let ours = state == MergeRequestState::Merged || self.fix_close_planned(task, &mr)?;
        let finding_id = match &row {
            Some(_) => Some(
                fix_of(task)?
                    .ok_or_else(|| invalid("not a fix task"))?
                    .finding_id,
            ),
            None => None,
        };
        self.db.record_fix_pr_outcome(&FixPrOutcome {
            merge_request: mr.clone(),
            attempt_id: attempt_id.map(str::to_owned),
            event: if state == MergeRequestState::Merged {
                "merge_request.merged"
            } else if ours {
                "merge_request.closed"
            } else {
                "merge_request.closed_by_someone"
            }
            .into(),
            payload: serde_json::json!({"repository": mr.repository_id, "number": mr.number, "url": mr.url, "head": mr.head_commit}),
            row: finding_id.zip(row),
            task_state: task_state.map(|(state, actor)| (state, actor.to_owned())),
        })?;
        if ours {
            let policy: ResolvedProjectPolicy =
                serde_json::from_str(&task.policy_snapshot).map_err(|e| invalid(e.to_string()))?;
            self.cleanup_proposal_branch(task, attempt_id, &policy, &mr, Timestamp::now());
        }
        Ok(())
    }

    /// Reconciles a fix task awaiting review: a merged fix PR fixes the row, queues the issue's
    /// close in case the forge did not close it, and finishes the task; one closed unmerged by
    /// someone declines the fix and closes the task.
    ///
    /// While the fix's forge is another instance, the PR's number names another pull request
    /// there, or none: nothing is read and the task keeps its state.
    pub(crate) fn reconcile_fix_task(&mut self, task: &Task) -> Result<TaskState> {
        if self.fix_instance_changed(task)?.is_some() {
            return Ok(task.state);
        }
        let policy: ResolvedProjectPolicy =
            serde_json::from_str(&task.policy_snapshot).map_err(|e| invalid(e.to_string()))?;
        for mr in self.db.list_merge_requests(&task.id)? {
            if mr.state != MergeRequestState::Open {
                continue;
            }
            let repo = policy
                .repositories
                .get(&mr.repository_id)
                .ok_or_else(|| invalid("the fix PR's repository is not in its policy"))?;
            let info = self
                .fix_forge(task, &mr.repository_id)?
                .required()?
                .get_merge_request(&repo.remote, mr.number)?;
            match info.state {
                RemoteState::Open => {
                    let repo = repo.clone();
                    match self.check_fix_conflict(task, &repo, &mr, &info) {
                        Ok(Some(state)) => return Ok(state),
                        Ok(None) => {}
                        Err(error @ OrchestratorError::Store(_)) => return Err(error),
                        // The check only decides whether to revise; the PR stays as it is.
                        Err(error) => {
                            tracing::warn!(task = %task.id, number = mr.number, %error, "fix PR conflict check failed");
                        }
                    }
                }
                RemoteState::Merged => {
                    self.record_fix_merged(task, None, &mr)?;
                    return Ok(TaskState::Done);
                }
                RemoteState::Closed => {
                    let row = self.fix_closed_unmerged(task, &mr)?;
                    self.record_fix_pr_state(
                        task,
                        None,
                        &mr,
                        &FixClose::Closed,
                        row,
                        Some((TaskState::Closed, "forge")),
                    )?;
                    return Ok(TaskState::Closed);
                }
            }
        }
        Ok(TaskState::AwaitingReview)
    }

    /// Observes the open fix PRs of fix tasks that ended without them, such as a task a person
    /// closed: they keep their slot until merged or closed, and their outcome still counts. A
    /// fix whose forge is another instance is left as it is.
    pub(crate) fn observe_retired_fix_prs(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        let rows = match self.db.improvement_issues_with_fixes() {
            Ok(rows) => rows,
            Err(error) => return vec![format!("fix PRs: {error}")],
        };
        for row in rows {
            let Some(task_id) = &row.fix_task_id else {
                continue;
            };
            if let Err(error) = self.observe_retired_fix_pr(task_id) {
                errors.push(format!("{task_id}: {error}"));
            }
        }
        errors
    }

    fn observe_retired_fix_pr(&mut self, task_id: &str) -> Result<()> {
        let task = self.db.get_task(task_id)?;
        if !task.state.is_terminal() || self.fix_instance_changed(&task)?.is_some() {
            return Ok(());
        }
        self.recover_fix_publications(&task)?;
        let policy: ResolvedProjectPolicy =
            serde_json::from_str(&task.policy_snapshot).map_err(|e| invalid(e.to_string()))?;
        for mr in self.db.list_merge_requests(&task.id)? {
            if mr.state != MergeRequestState::Open {
                continue;
            }
            let repo = policy
                .repositories
                .get(&mr.repository_id)
                .ok_or_else(|| invalid("the fix PR's repository is not in its policy"))?;
            let info = self
                .fix_forge(&task, &mr.repository_id)?
                .required()?
                .get_merge_request(&repo.remote, mr.number)?;
            match info.state {
                RemoteState::Open => {}
                RemoteState::Merged => self.record_fix_merged(&task, None, &mr)?,
                RemoteState::Closed => {
                    let row = self.fix_closed_unmerged(&task, &mr)?;
                    self.record_fix_pr_state(&task, None, &mr, &FixClose::Closed, row, None)?;
                }
            }
        }
        Ok(())
    }
}

impl Orchestrator {
    /// Resolves the task's publication plans that have no recorded PR: an interrupted publication
    /// may have created the PR without learning so. Reads the task's branch, in any state, and
    /// records the bot's PR into the configured target it finds there, at its observed head when
    /// the task planned that head and otherwise at the last planned one (so the ownership checks
    /// of a close leave a PR someone else pushed to open). Each resolution records
    /// `fix.publication_recovered`, also when no PR exists; until then the plan keeps its row's
    /// slot. The PR's state is observed afterwards like that of any recorded fix PR.
    pub(crate) fn recover_fix_publications(&mut self, task: &Task) -> Result<()> {
        let mut planned: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        let mut pending: std::collections::BTreeSet<String> = Default::default();
        for event in self.db.list_events(&task.id)? {
            let Some(repository) = event.payload["repository"].as_str() else {
                continue;
            };
            match event.kind.as_str() {
                "manual_publication.planned" => {
                    if let Some(head) = event.payload["head"].as_str() {
                        planned
                            .entry(repository.to_owned())
                            .or_default()
                            .push(head.to_owned());
                    }
                    pending.insert(repository.to_owned());
                }
                "fix.publication_recovered" => {
                    pending.remove(repository);
                }
                _ => {}
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        for repository in pending {
            if self.db.get_merge_request(&task.id, &repository)?.is_some() {
                continue;
            }
            let heads = planned.remove(&repository).unwrap_or_default();
            let payload = match self.find_fix_publication(task, &repository, &heads)? {
                Some((mr, observed)) => {
                    self.db.upsert_merge_request(&mr)?;
                    recovered(&mr, &observed.head_commit)
                }
                None => serde_json::json!({"repository": repository, "number": null}),
            };
            self.db.record_event(
                Some(&task.id),
                None,
                "orchestrator",
                "fix.publication_recovered",
                payload,
            )?;
        }
        Ok(())
    }

    /// The bot's PR into the configured target on the task's branch, in any state, for a planned
    /// publication without a receipt: an open one first, otherwise the latest. Its receipt, still
    /// open, is at the observed head when the task planned that head and otherwise at the last
    /// planned one (`heads`), so the ownership checks of a close leave a PR someone else pushed to
    /// open. Stores nothing.
    fn find_fix_publication(
        &self,
        task: &Task,
        repository: &str,
        heads: &[String],
    ) -> Result<Option<(PublishedMergeRequest, artidezi_forge::MergeRequestInfo)>> {
        let policy: ResolvedProjectPolicy =
            serde_json::from_str(&task.policy_snapshot).map_err(|e| invalid(e.to_string()))?;
        let branch = format!("artidezi/{}", task.id);
        let repo = policy
            .repositories
            .get(repository)
            .ok_or_else(|| invalid("the planned repository is not in the fix's policy"))?;
        let bot_login = self
            .config
            .forges
            .get(&repo.forge)
            .map(|forge| forge.bot_login.clone())
            .ok_or_else(|| invalid("the forge is no longer configured"))?;
        let mut found: Vec<_> = self
            .fix_forge(task, repository)?
            .required()?
            .proposals_for_branch(&repo.remote, &branch)?
            .into_iter()
            .filter(|info| {
                same_bot_login(&info.author_login, &bot_login)
                    && info.source_branch == branch
                    && info.target_branch == repo.branch
            })
            .collect();
        // An open PR first, otherwise the latest one.
        found.sort_by_key(|info| (info.state == RemoteState::Open, info.number));
        let Some(info) = found.pop() else {
            return Ok(None);
        };
        let head = if heads.iter().any(|head| head == info.head_commit.as_str()) {
            info.head_commit.0.clone()
        } else {
            heads.last().cloned().unwrap_or_default()
        };
        Ok(Some((
            PublishedMergeRequest {
                task_id: task.id.clone(),
                repository_id: repository.to_owned(),
                forge: repo.forge.clone(),
                number: info.number,
                url: info.url.clone(),
                source_branch: branch,
                head_commit: head,
                state: MergeRequestState::Open,
                updated_at: Timestamp::now(),
            },
            info,
        )))
    }

    /// Before a fix task publishes into a repository it planned a publication for but holds no
    /// receipt of, looks for the PR whose creation response was lost, as
    /// [`Self::recover_fix_publications`] does. An open one is recorded and revised like any
    /// other. One that a person merged meanwhile is the fix: its merged receipt is stored with
    /// the fix's outcome in one transaction (the row is fixed, the issue's close is queued while
    /// it is open, and the task is done). One closed unmerged declines the fix, unless the task
    /// planned the close, and closes the task. Either way nothing is published.
    pub(crate) fn recover_lost_fix_creation(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        repository: &str,
    ) -> Result<LostCreation> {
        let heads: Vec<String> = self
            .db
            .list_events(&task.id)?
            .into_iter()
            .filter(|event| {
                event.kind == "manual_publication.planned"
                    && event.payload["repository"] == repository
            })
            .filter_map(|event| event.payload["head"].as_str().map(str::to_owned))
            .collect();
        if heads.is_empty() {
            return Ok(LostCreation::None);
        }
        let Some((mr, observed)) = self.find_fix_publication(task, repository, &heads)? else {
            return Ok(LostCreation::None);
        };
        // The receipt, and for a decided PR its outcome, are stored before the recovery is
        // noted, so that a crash in between never frees the plan's slot without a receipt.
        let found = match observed.state {
            RemoteState::Open => {
                self.db.upsert_merge_request(&mr)?;
                LostCreation::Open(mr.clone())
            }
            RemoteState::Merged => {
                self.record_fix_merged(task, Some(&attempt.id), &mr)?;
                LostCreation::Decided
            }
            RemoteState::Closed => {
                let row = self.fix_closed_unmerged(task, &mr)?;
                let current = self.db.get_task(&task.id)?.state;
                let task_state = (!current.is_terminal()).then_some((TaskState::Closed, "forge"));
                self.record_fix_pr_state(
                    task,
                    Some(&attempt.id),
                    &mr,
                    &FixClose::Closed,
                    row,
                    task_state,
                )?;
                LostCreation::Decided
            }
        };
        self.db.record_event(
            Some(&task.id),
            Some(&attempt.id),
            "orchestrator",
            "fix.publication_recovered",
            recovered(&mr, &observed.head_commit),
        )?;
        Ok(found)
    }

    /// The row's change for a fix PR found closed unmerged: none when ArtiDezi planned the close,
    /// otherwise the fix was declined.
    fn fix_closed_unmerged(
        &self,
        task: &Task,
        mr: &PublishedMergeRequest,
    ) -> Result<Option<FixRowChange>> {
        Ok(if self.fix_close_planned(task, mr)? {
            None
        } else {
            Some(fix_declined(task, mr))
        })
    }

    /// Retires the fixes of rows whose issue ended: a fix task that is not terminal is retired,
    /// and every open fix PR of the row is closed under the supersession ownership checks, whatever
    /// its task's state. A PR someone else changed is left open, recorded on the row. While the
    /// fix's forge is another instance, the fix is left as it is and the row notes why.
    pub(crate) fn retire_ended_fixes(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        let rows = match self.db.improvement_issues_with_fixes() {
            Ok(rows) => rows,
            Err(error) => return vec![format!("ended fixes: {error}")],
        };
        for row in rows.into_iter().filter(|row| row.state.issue_ended()) {
            if let Err(error) = self.retire_ended_fix(&row) {
                errors.push(format!("{}: {error}", row.finding_id));
            }
        }
        errors
    }

    fn retire_ended_fix(&mut self, row: &ImprovementIssue) -> Result<()> {
        let Some(task_id) = &row.fix_task_id else {
            return Ok(());
        };
        let task = self.db.get_task(task_id)?;
        if let Some(reason) = self.fix_instance_changed(&task)? {
            self.db.leave_improvement_issue(
                &row.finding_id,
                row.state,
                &format!("left as it is: {reason}"),
                None,
                Timestamp::now(),
            )?;
            return Ok(());
        }
        let number = row.issue_number.unwrap_or_default();
        let why = match row.state {
            ImprovementIssueState::Unlabelled => format!("#{number} no longer carries the label"),
            ImprovementIssueState::Gone => format!("#{number} was deleted"),
            _ => format!("#{number} was closed"),
        };
        self.retire_fix_task(&task, &why)?;
        let task = self.db.get_task(task_id)?;
        let events = self.db.list_events(&task.id)?;
        for mr in self.db.list_merge_requests(&task.id)? {
            if mr.state != MergeRequestState::Open {
                continue;
            }
            // A conflict is recorded once; the PR keeps its slot until it is merged or closed.
            if events.iter().any(|event| {
                event.kind == "fix.close_conflict"
                    && event.payload["number"] == mr.number
                    && event.payload["head"] == mr.head_commit.as_str()
            }) {
                continue;
            }
            if let FixClose::Conflict(reason) =
                self.close_fix_pr(&task, None, &mr, &format!("Closed because {why}."))?
            {
                self.db.change_fix_row(
                    &row.finding_id,
                    Some(&task.id),
                    &FixRowChange {
                        observation: Some(reason.clone()),
                        ..FixRowChange::event(
                            "improvement.fix_left_open",
                            serde_json::json!({"fix_task": task.id, "number": mr.number, "reason": reason}),
                        )
                    },
                    Timestamp::now(),
                )?;
            }
        }
        Ok(())
    }

    /// **Try again**: queues a new fix task for an open row whose last fix ended without an open
    /// fix PR, such as a declined fix or a fix task a person closed. It joins the next batch.
    /// Refused while the row's forge is another instance, where its issue is not.
    pub fn try_fix_again(&mut self, finding_id: &str, actor: &str) -> Result<ImprovementIssue> {
        let row = self
            .db
            .get_improvement_issue(finding_id)?
            .ok_or_else(|| invalid(format!("unknown finding {finding_id}")))?;
        if row.kind != ImprovementIssueKind::Fix
            || row.state != ImprovementIssueState::Open
            || row.fixed
        {
            return Err(invalid(
                "only open issues ArtiDezi fixes and has not fixed can be tried again",
            ));
        }
        if let Some(reason) = self.row_instance_changed(&row)? {
            return Err(invalid(format!(
                "{reason}; try again once it points at the issue's instance"
            )));
        }
        if !self.db.retry_fix(finding_id, actor, Timestamp::now())? {
            return Err(invalid(
                "a fix is still in progress or its PR is open; close it first",
            ));
        }
        self.db
            .get_improvement_issue(finding_id)?
            .ok_or_else(|| invalid("the row is gone"))
    }
}

/// How many revisions a fix task gets for conflicts with its target before it waits for a person.
const CONFLICT_REVISIONS: usize = 2;

/// The event of the revision that follows a failed verification.
const VERIFICATION_REVISION: &str = "fix.verification_revision";

const VERIFICATION_FEEDBACK: &str = "ArtiDezi asked for this revision: the supervisor's verification of the previous attempt failed, so nothing was published. The results above show the end of its output. Find out why. If the previous change caused the failure, correct it. If something else did, such as a full disk, a failed download or a tool that was not set up properly, re-apply the previous change and make sure that the verification commands pass in the original environment. If they also fail without the change, for a reason this fix should not address, use `needs_human` and explain it.";

impl Orchestrator {
    /// Runs the in-memory merge check of an open fix PR against its current target. On a conflict
    /// it revises the fix on the new base, which updates the PR with a lease on its recorded head;
    /// after [`CONFLICT_REVISIONS`], or when someone else pushed to the branch, the PR waits for a
    /// person (`fix.needs_attention`) and the task keeps observing it.
    fn check_fix_conflict(
        &mut self,
        task: &Task,
        repo: &artidezi_config::resolve::ResolvedRepository,
        mr: &PublishedMergeRequest,
        info: &artidezi_forge::MergeRequestInfo,
    ) -> Result<Option<TaskState>> {
        let forge = self.fix_forge(task, &mr.repository_id)?.required()?;
        let target = forge.branch_head(&repo.remote, &repo.branch)?;
        let base = task
            .repositories
            .iter()
            .find(|base| base.repository_id == mr.repository_id)
            .map(|base| base.base_commit.as_str());
        if base == Some(target.as_str()) {
            return Ok(None);
        }
        let key = (task.id.clone(), mr.number);
        let checked = (target.0.clone(), info.head_commit.0.clone());
        if self.fix_conflict_checks.get(&key) == Some(&checked) {
            return Ok(None);
        }
        if info.head_commit.as_str() != mr.head_commit {
            self.fix_needs_attention(
                task,
                mr,
                &target,
                &info.head_commit,
                "someone else pushed to the fix PR's branch",
            )?;
            self.fix_conflict_checks.insert(key, checked);
            return Ok(None);
        }
        let cache = self.cache(&repo.forge, &repo.remote)?;
        let local_ref = format!("refs/artidezi/fix/{}/{}", task.id, mr.number);
        cache.fetch(
            &forge.clone_url(&repo.remote),
            &[
                &format!("+refs/heads/{0}:refs/heads/{0}", repo.branch),
                &format!(
                    "+{}:{local_ref}",
                    forge.merge_request_ref(&repo.remote, mr.number)?
                ),
            ],
            forge.git_credentials(&repo.remote)?.as_ref(),
        )?;
        let git = git2::Repository::open_bare(cache.path())?;
        let oid = |sha: &str| git2::Oid::from_str(sha).map_err(|e| invalid(e.to_string()));
        let (target_oid, head_oid) = (oid(target.as_str())?, oid(&mr.head_commit)?);
        if git.refname_to_id(&format!("refs/heads/{}", repo.branch))? != target_oid
            || git.refname_to_id(&local_ref)? != head_oid
        {
            return Err(artidezi_forge::ForgeError::Temporary(
                "the fix PR or its target moved while it was checked".into(),
            )
            .into());
        }
        let paths = artidezi_git::conflicts::conflicting_paths(&git, target_oid, head_oid)?;
        if paths.is_empty() {
            self.fix_conflict_checks.insert(key, checked);
            return Ok(None);
        }
        let paths: Vec<String> = paths.into_iter().take(20).collect();
        let revisions = self
            .db
            .list_events(&task.id)?
            .iter()
            .filter(|event| event.kind == "fix.conflict_revision")
            .count();
        if revisions >= CONFLICT_REVISIONS {
            self.fix_needs_attention(
                task,
                mr,
                &target,
                &info.head_commit,
                &format!(
                    "the fix PR conflicts with `{}` again after {CONFLICT_REVISIONS} revisions",
                    repo.branch
                ),
            )?;
            self.fix_conflict_checks.insert(key, checked);
            return Ok(None);
        }
        let mut feedback = format!(
            "The fix PR #{} no longer merges cleanly into `{}`, which is now at `{}`. Redo the fix on \
             the current base. Conflicting paths:\n",
            mr.number,
            repo.branch,
            &target.as_str()[..12.min(target.as_str().len())]
        );
        for path in &paths {
            let _ = writeln!(feedback, "- {path}");
        }
        // Only a queued revision counts against the budget: the event is committed with the
        // revision's attempt, so a revision that fails before (such as on a refused base or a
        // withdrawn permission) is tried again on the next check without using a revision.
        self.request_revision_recording(
            &task.id,
            &feedback,
            "orchestrator",
            Some((
                "fix.conflict_revision",
                serde_json::json!({"repository": mr.repository_id, "number": mr.number, "head": mr.head_commit, "target": target, "paths": paths}),
            )),
        )?;
        self.fix_conflict_checks.remove(&key);
        Ok(Some(TaskState::Working))
    }

    /// Records once per observed head and target that a fix PR waits for a person.
    fn fix_needs_attention(
        &mut self,
        task: &Task,
        mr: &PublishedMergeRequest,
        target: &CommitSha,
        head: &CommitSha,
        reason: &str,
    ) -> Result<()> {
        let recorded = self.db.list_events(&task.id)?.iter().any(|event| {
            event.kind == "fix.needs_attention"
                && event.payload["number"] == mr.number
                && event.payload["head"] == head.as_str()
                && event.payload["target"] == target.as_str()
        });
        if !recorded {
            self.db.record_event(
                Some(&task.id),
                None,
                "orchestrator",
                "fix.needs_attention",
                serde_json::json!({"repository": mr.repository_id, "number": mr.number, "head": head, "target": target, "reason": reason}),
            )?;
        }
        Ok(())
    }
}
