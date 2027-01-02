// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Domain records as stored. State machines are enforced by [`crate::Db`] on every transition.

use artidezi_config::model::DeliveryMode;
use artidezi_contract::common::{ArtifactRef, Outcome};
use artidezi_contract::time::Timestamp;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    /// Free-form instructions posted by an authenticated human.
    Manual,
    /// Evaluation of an existing bot merge request discovered by polling.
    Renovate,
    /// Assessment of a PR selected by a configured discovery handler.
    PullRequest,
    /// A fix of one improvement issue ArtiDezi opened, in a PR of its own.
    Improvement,
}

/// Persistent source tracking. Human holds and budgets survive new tasks and restarts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrackedPullRequest {
    pub id: String,
    pub project: String,
    pub repository_id: String,
    pub forge: String,
    pub remote: String,
    pub number: u64,
    pub url: String,
    /// Latest observed source title and closure state; older records may omit them.
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub closed: bool,
    pub handler_id: String,
    pub observed_head: String,
    pub head_observed_at: Timestamp,
    pub last_task_id: Option<String>,
    pub runs: u32,
    /// Automatic work on this change is stopped. Changed together with `hold`; records from older
    /// controllers can be paused without one.
    pub paused: bool,
    pub status: String,
    /// Why this change is stuck and what moves it on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<Hold>,
    /// A known unresolved source can be revisited without listing its repository again.
    #[serde(default)]
    pub follow_up: Option<PullRequestFollowUp>,
    /// The latest head found to conflict with its target before evaluation; no task was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_conflict: Option<TargetConflict>,
    /// A head a person explicitly resumed despite its recorded target conflict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_conflict_waived_head: Option<String>,
    /// Automatic evaluations of the current change outside `runs`.
    #[serde(default, skip_serializing_if = "Reevaluations::is_default")]
    pub reevaluations: Reevaluations,
    /// The task whose queuing counted the latest run in `runs`. Older records omit it and are
    /// never refunded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_run_task_id: Option<String>,
}

impl TrackedPullRequest {
    /// Places a hold. An operator's pause stays in force: automation never replaces or releases it.
    pub fn place_hold(&mut self, hold: Hold) {
        if self.operator_paused() && hold.reason != HoldReason::OperatorPause {
            return;
        }
        self.paused = hold.stops_automatic_work();
        self.status = hold.message.clone();
        self.hold = Some(hold);
    }

    pub fn release_hold(&mut self) {
        self.paused = false;
        self.hold = None;
    }

    /// Gives back the run that queuing `task_id` counted, when its first attempt was cancelled
    /// before any worker leased it. Retries are not refunded: their prompt relies on the result of
    /// the evaluation they follow.
    pub fn refund_queued_run(&mut self, task_id: &str) -> bool {
        if self.queued_run_task_id.as_deref() != Some(task_id) {
            return false;
        }
        self.queued_run_task_id = None;
        self.runs = self.runs.saturating_sub(1);
        true
    }

    pub fn operator_paused(&self) -> bool {
        self.hold
            .as_ref()
            .is_some_and(|hold| hold.reason == HoldReason::OperatorPause)
    }
}

/// Evaluations that retries started, counted until the change itself differs or a person acts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reevaluations {
    /// The next evaluation of this change is this kind of retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<EvaluationRetry>,
    #[serde(default)]
    pub failed: u32,
    #[serde(default)]
    pub target_change: u32,
    #[serde(default)]
    pub retry_later: u32,
    /// Not reset by a change that differs.
    #[serde(default)]
    pub retry_later_slow: u32,
}

impl Reevaluations {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn used(&self, kind: EvaluationRetry) -> u32 {
        match kind {
            EvaluationRetry::Failed => self.failed,
            EvaluationRetry::TargetChange => self.target_change,
            EvaluationRetry::RetryLater => self.retry_later,
            EvaluationRetry::RetryLaterSlow => self.retry_later_slow,
            EvaluationRetry::Unknown => u32::MAX,
        }
    }

    pub fn count(&mut self, kind: EvaluationRetry) {
        match kind {
            EvaluationRetry::Failed => self.failed += 1,
            EvaluationRetry::TargetChange => self.target_change += 1,
            EvaluationRetry::RetryLater => self.retry_later += 1,
            EvaluationRetry::RetryLaterSlow => self.retry_later_slow += 1,
            EvaluationRetry::Unknown => {}
        }
    }

    /// Starts over for a change that differs. A slow wait goes on.
    pub fn restart(&mut self) {
        *self = Self {
            retry_later_slow: self.retry_later_slow,
            ..Self::default()
        };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvaluationRetry {
    /// The run broke, or produced no acceptable result.
    Failed,
    /// The target moved, or the change was rebased without changing itself.
    TargetChange,
    /// The agent reported a temporary blocker.
    RetryLater,
    /// The agent reported one that takes longer to clear.
    RetryLaterSlow,
    /// Not understood by this controller.
    #[serde(other)]
    Unknown,
}

/// What keeps a change, or a task without one, from moving on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    pub reason: HoldReason,
    pub message: String,
    /// What lets automation release it; only a person can when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub releases: Vec<HoldRelease>,
    pub since: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// Source head and target commit of the held assessment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Automatic retries scheduled so far, including the one `next_at` announces.
    #[serde(default)]
    pub retries: u32,
    #[serde(default)]
    pub max_retries: u32,
    /// When automation looks at it next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_at: Option<Timestamp>,
    /// The evaluation that `next_at` starts. Delivery and checks have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<EvaluationRetry>,
    /// A later head that needs no look of its own: it carries the same change as `head`, or it waits
    /// for the next evaluation of a slow blocker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebased_head: Option<String>,
    /// A moved head is not looked at again before this, after something kept it from release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_until: Option<Timestamp>,
}

impl Hold {
    pub fn new(reason: HoldReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
            releases: vec![],
            since: Timestamp::now(),
            task_id: None,
            head: None,
            target: None,
            retries: 0,
            max_retries: 0,
            next_at: None,
            retry: None,
            rebased_head: None,
            blocked_until: None,
        }
    }

    pub fn releases_on(&self, release: HoldRelease) -> bool {
        self.releases.contains(&release)
    }

    /// Whether automation continues by itself, so that nobody needs to look. Such a task waits in
    /// its own state, and discovery needs no separate stop.
    pub fn waits(&self) -> bool {
        match self.reason {
            HoldReason::Delivery => true,
            HoldReason::FailedRun => self.retry == Some(EvaluationRetry::Failed),
            HoldReason::TemporaryBlocker => matches!(
                self.retry,
                Some(EvaluationRetry::RetryLater | EvaluationRetry::RetryLaterSlow)
            ),
            _ => false,
        }
    }

    pub fn stops_automatic_work(&self) -> bool {
        !self.waits()
    }

    pub fn due(&self, now: Timestamp) -> bool {
        self.next_at.is_some_and(|at| at <= now)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldReason {
    /// A person stopped automatic work. Never released automatically.
    OperatorPause,
    /// The agent needs a decision from a person.
    Question,
    /// The agent reported a temporary blocker.
    TemporaryBlocker,
    /// The run broke, or produced no acceptable result.
    FailedRun,
    /// Forge checks of the assessed head failed before approval or merging.
    FailedChecks,
    /// A temporary failure interrupted delivery of a validated result; it is tried again.
    Delivery,
    /// Delivery was refused, or still failed after its retries.
    DeliveryStopped,
    /// The change could not be routed or prepared under the current configuration.
    Intake,
    /// The automatic evaluation budget is used up.
    Budget,
    /// Recorded before holds were typed, or by a newer controller.
    #[serde(other)]
    Unclassified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldRelease {
    Time,
    GreenChecks,
    NewHead,
    TargetMoved,
    /// Not understood by this controller.
    #[serde(other)]
    Unknown,
}

/// A hold to record together with its task's state and audit event.
pub struct TaskHold<'a> {
    pub task_id: &'a str,
    pub attempt_id: &'a str,
    pub state: TaskState,
    pub event: &'a str,
    pub payload: serde_json::Value,
    /// The held incoming change, already carrying its hold.
    pub source: Option<&'a TrackedPullRequest>,
    /// The hold of a task without an incoming change.
    pub hold: Option<&'a Hold>,
}

/// A source head that does not merge cleanly into the recorded target commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetConflict {
    pub head: String,
    pub target: String,
    pub paths: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PullRequestFollowUp {
    pub at: Timestamp,
    pub reason: PullRequestFollowUpReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestFollowUpReason {
    Settling,
    Checks,
    Draft,
    Capacity,
    Retry,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    /// An attempt is queued or running.
    Working,
    /// A validated unchanged source assessment is waiting for forge CI before approval/merge.
    WaitingForCi,
    /// A temporary failure interrupted delivery of the validated result, or the run failed; it is
    /// tried again.
    WaitingToRetry,
    /// The latest attempt produced a proposal that is published and awaits a human or automerge.
    AwaitingReview,
    /// The latest attempt asked for human input, or validation failed and a human must decide.
    NeedsHuman,
    /// Delivered: merged, pushed or approved. Terminal.
    Done,
    /// Closed by a human without delivery. Terminal.
    Closed,
}

impl TaskState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Closed)
    }

    pub fn can_transition_to(self, next: Self) -> bool {
        use TaskState::*;
        matches!(
            (self, next),
            (
                Working,
                WaitingForCi | WaitingToRetry | AwaitingReview | NeedsHuman | Done | Closed
            ) | (WaitingForCi, Working | NeedsHuman | Done | Closed)
                | (WaitingToRetry, Working | NeedsHuman | Closed)
                | (AwaitingReview, Working | NeedsHuman | Done | Closed)
                | (NeedsHuman, Working | WaitingToRetry | Done | Closed)
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::WaitingForCi => "waiting_for_ci",
            Self::WaitingToRetry => "waiting_to_retry",
            Self::AwaitingReview => "awaiting_review",
            Self::NeedsHuman => "needs_human",
            Self::Done => "done",
            Self::Closed => "closed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptState {
    /// Waiting for a worker of the right pool.
    Queued,
    /// Leased by a worker; heartbeats extend the lease.
    Leased,
    /// The worker uploaded an attempt record; the orchestrator has not judged it yet.
    Uploaded,
    /// Validated: the result and any commit series passed every orchestrator check.
    Valid,
    /// Validation failed; details in `validation_problems`.
    Invalid,
    /// The lease expired without an upload.
    Lost,
    /// Cancelled before completion.
    Cancelled,
}

impl AttemptState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Valid | Self::Invalid | Self::Lost | Self::Cancelled
        )
    }

    pub fn can_transition_to(self, next: Self) -> bool {
        use AttemptState::*;
        matches!(
            (self, next),
            (Queued, Leased | Cancelled)
                | (Leased, Uploaded | Lost | Cancelled)
                | (Uploaded, Valid | Invalid)
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Leased => "leased",
            Self::Uploaded => "uploaded",
            Self::Valid => "valid",
            Self::Invalid => "invalid",
            Self::Lost => "lost",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    /// Stable instance-wide human reference, assigned on insertion. Zero before insertion.
    #[serde(default)]
    pub number: i64,
    pub project: String,
    pub kind: TaskKind,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    /// Authenticated actor that created the task (a UI user or the poller).
    pub created_by: String,
    /// Untrusted free-form instructions or the discovered merge-request description.
    pub instructions: String,
    pub delivery_mode: DeliveryMode,
    pub agent_profile: String,
    /// Frozen [`artidezi_config::ResolvedProjectPolicy`] as JSON.
    pub policy_snapshot: String,
    pub policy_digest: String,
    pub state: TaskState,
    pub repositories: Vec<TaskRepository>,
}

/// A task without its instructions and frozen policy. Those hold most of a task's size, so listings
/// leave them out.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskSummary {
    pub id: String,
    pub number: i64,
    pub project: String,
    pub kind: TaskKind,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub created_by: String,
    pub delivery_mode: DeliveryMode,
    pub agent_profile: String,
    pub policy_digest: String,
    pub state: TaskState,
    pub repositories: Vec<TaskRepository>,
}

/// Which tasks a listing returns. Unset fields don't restrict it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TaskFilter {
    pub state: Option<TaskState>,
    pub project: Option<String>,
    /// Returns only this many of the matching tasks, newest first.
    pub limit: Option<u32>,
}

/// The exact base a task works from. Frozen at creation; revisions record a new base per attempt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskRepository {
    pub repository_id: String,
    pub branch: String,
    pub base_commit: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Attempt {
    pub id: String,
    pub task_id: String,
    pub number: u32,
    pub state: AttemptState,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub worker_pool: String,
    pub job: ArtifactRef,
    /// Authenticated human feedback that triggered this revision, if any.
    pub human_feedback: Option<String>,
    /// Controller backoff; independent of the immutable job and a worker's lease.
    #[serde(default)]
    pub not_before: Option<Timestamp>,
    pub attempt_record: Option<ArtifactRef>,
    pub result: Option<ArtifactRef>,
    pub outcome: Option<Outcome>,
    pub validation_problems: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Lease {
    pub attempt_id: String,
    pub worker_pool: String,
    pub worker_id: String,
    pub leased_at: Timestamp,
    pub expires_at: Timestamp,
}

/// Supervisor observations and operator scheduling controls, not independent attestation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Worker {
    pub worker_pool: String,
    pub worker_id: String,
    pub last_seen: Timestamp,
    pub quarantined: bool,
    /// The supervisor reported that it takes no work until it has enough free disk space.
    pub waiting_for_disk: bool,
    pub drained: bool,
    pub harnesses: Vec<artidezi_contract::wire::AdvertisedHarness>,
    pub tags: Vec<String>,
    pub cooldown_until: Option<Timestamp>,
    pub attempt_id: Option<String>,
    pub task_number: Option<i64>,
    pub lease_expires_at: Option<Timestamp>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeRequestState {
    Open,
    Merged,
    Closed,
}

impl MergeRequestState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }
}

/// A merge request ArtiDezi published for a task. One per read_write repository at most.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublishedMergeRequest {
    pub task_id: String,
    pub repository_id: String,
    pub forge: String,
    pub number: u64,
    pub url: String,
    pub source_branch: String,
    /// Head of the source branch as ArtiDezi last wrote it; the lease for rewrites.
    pub head_commit: String,
    pub state: MergeRequestState,
    pub updated_at: Timestamp,
}

/// Append-only audit event.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: i64,
    pub at: Timestamp,
    pub task_id: Option<String>,
    pub attempt_id: Option<String>,
    pub actor: String,
    pub kind: String,
    pub payload: serde_json::Value,
}

/// What an attention item asks of people.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionKind {
    /// Only a person can move it on.
    Decision,
    /// Automatic retries or waits that have not recovered within their grace period.
    Stuck,
    /// An instance problem, shown to administrators only.
    System,
    /// Activity from people on the forge that nobody answered yet, seen by observation only.
    People,
    /// Recorded by a newer controller.
    #[serde(other)]
    Unknown,
}

impl AttentionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Stuck => "stuck",
            Self::System => "system",
            Self::People => "people",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionSeverity {
    /// A person must act.
    Action,
    Info,
    #[serde(other)]
    Unknown,
}

/// Display fields of an attention item. Only `untrusted_title` is untrusted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionDetails {
    /// Trusted short name of the subject, such as `owner/repo #12` or `Task #7`.
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_number: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_pool: Option<String>,
    /// The improvement row of an issue ArtiDezi opened, shown on the Improvements page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding_id: Option<String>,
    /// Untrusted text: the source PR's forge title, or the first line of a manual task's instructions.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub untrusted_title: String,
    /// A forge page built by the controller from configuration and trusted identifiers, for
    /// subjects ArtiDezi has no page of its own for, such as an observed issue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge_url: Option<String>,
    /// The forge page is an issue's rather than a pull request's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forge_issue: bool,
    /// Activity from people: the author has waited long enough to show it as waiting for a
    /// reply. A display field, so it changes no revision: becoming overdue neither ends a snooze
    /// nor makes the item new again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waiting_for_reply: bool,
}

/// One classification of a subject by the attention projection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttentionObservation {
    /// `source:<id>`, `task:<id>` or `pool:<name>`.
    pub subject: String,
    pub project: Option<String>,
    pub kind: AttentionKind,
    pub severity: AttentionSeverity,
    /// Why, as a stable code. A different kind or reason is a new revision.
    pub reason: String,
    /// When the evidence says the problem began; a new episode opens then, never in the future.
    pub since: Timestamp,
    pub grace_seconds: u32,
    pub details: AttentionDetails,
}

/// A derived attention item: one episode of one subject.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttentionItem {
    pub subject: String,
    pub episode: i64,
    pub project: Option<String>,
    pub kind: AttentionKind,
    pub severity: AttentionSeverity,
    pub reason: String,
    /// Changes only with the kind or reason, not with age, counts or display fields.
    pub revision: i64,
    pub opened_at: Timestamp,
    /// Opened plus the kind's grace period; the item is shown from then on.
    pub eligible_at: Timestamp,
    pub resolved_at: Option<Timestamp>,
    pub details: AttentionDetails,
}

impl AttentionItem {
    pub fn eligible(&self, now: Timestamp) -> bool {
        self.resolved_at.is_none() && self.eligible_at <= now
    }

    /// What is needed, in a few words, such as `Review needed`.
    pub fn needed(&self) -> &'static str {
        if self.kind == AttentionKind::People && self.details.waiting_for_reply {
            return "Waiting for a reply";
        }
        match (self.kind, self.reason.as_str()) {
            (AttentionKind::Decision, "question") => "Answer needed",
            (AttentionKind::Decision, "review_needed") => "Review needed",
            (AttentionKind::Decision, "merge_needed") => "Merge needed",
            (AttentionKind::Decision, "delivery_stopped") => "Retry or close",
            (AttentionKind::Decision, "intake") => "Check configuration",
            (AttentionKind::Decision, "unclassified") => "Check the hold",
            (AttentionKind::Decision, "failed_checks") => "Checks failed",
            (AttentionKind::Decision, "budget" | "failed_run" | "blocker") => "Resume or close",
            (AttentionKind::Decision, "fix_review_needed") => "Fix ready for review",
            (AttentionKind::Decision, "fix_needs_attention") => "Fix needs attention",
            (AttentionKind::Decision, "report_only") => "Report only",
            (AttentionKind::Decision, _) => "Decision needed",
            (AttentionKind::Stuck, "delivery_retry") => "Retrying delivery",
            (AttentionKind::Stuck, "failed_checks") => "Checks failing",
            (AttentionKind::Stuck, "run_retry") => "Run failed, retrying",
            (AttentionKind::Stuck, "blocker") => "Waiting on a blocker",
            (AttentionKind::Stuck, "target_conflict") => "Waiting for rebase",
            (AttentionKind::Stuck, "waiting_for_ci") => "Waiting for CI",
            (AttentionKind::Stuck, "automatic_merge") => "Waiting to merge",
            (AttentionKind::Stuck, "renovate_stale") => "No recent Renovate activity",
            (AttentionKind::Stuck, "renovate_config_error") => "Renovate config error",
            (AttentionKind::Stuck, _) => "Waiting to retry",
            (AttentionKind::System, "no_worker") => "No worker available",
            (AttentionKind::People, "new_issue") => "New issue",
            (AttentionKind::People, "new_pull_request") => "New pull request",
            (AttentionKind::People, "reopened") => "Reopened",
            (AttentionKind::People, "ready_for_review") => "Ready for review",
            // Only ArtiDezi's improvement issues, of all issues opened by automation, give it.
            (AttentionKind::People, "bot_comment") if self.details.forge_issue => {
                "Reply on improvement issue"
            }
            (AttentionKind::People, "bot_comment") => "Comment on bot PR",
            (AttentionKind::People, "changes_requested") => "Changes requested",
            (AttentionKind::People, "uncovered_bot") => "Bot PR, no handler",
            (AttentionKind::People, "unanswered") => "Waiting for a reply",
            (AttentionKind::People, "backlog") => "Open, no reply",
            _ => "Needs attention",
        }
    }

    /// Where the subject is shown: its forge page for observed subjects, otherwise the web UI
    /// path of its task, its incoming change, its improvement issue or the workers, under `base`. Built from trusted
    /// identifiers only.
    pub fn link(&self, base: &str) -> String {
        match &self.details.forge_url {
            Some(url) => url.clone(),
            None => format!("{base}{}", self.page_path()),
        }
    }

    /// Whether the link leaves ArtiDezi for the forge.
    pub fn links_to_forge(&self) -> bool {
        self.details.forge_url.is_some()
    }

    /// The web UI path that shows the subject: its task, its incoming change, its improvement
    /// issue or the workers. Built from trusted identifiers only.
    pub fn page_path(&self) -> String {
        let details = &self.details;
        if let Some(number) = details.task_number {
            return format!("/tasks/{number}");
        }
        if let (Some(source), Some(project)) = (&details.source_id, &self.project) {
            return format!(
                "/incoming-changes?project={}&filter=&q={}&page=1#source-{}",
                percent_encode(project),
                percent_encode(&details.label),
                percent_encode(source)
            );
        }
        if let (Some(finding), Some(project)) = (&details.finding_id, &self.project) {
            return format!(
                "/improvements?project={}&filter=&q={}&page=1#finding-{}",
                percent_encode(project),
                percent_encode(&details.label),
                percent_encode(finding)
            );
        }
        "/workers".to_owned()
    }
}

/// Percent-encodes everything except unreserved URL characters.
pub fn percent_encode(value: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(byte as char);
        } else {
            write!(out, "%{byte:02X}").unwrap();
        }
    }
    out
}

/// How long an item has been open, in words: `25 minutes`, `5 hours`, `1 day`, `3 days`.
pub fn attention_age(opened: Timestamp, now: Timestamp) -> String {
    let seconds = (now - opened).as_secs().max(0);
    let plural = |n: i64, unit: &str| format!("{n} {unit}{}", if n == 1 { "" } else { "s" });
    match seconds {
        0..3_600 => plural((seconds / 60).max(1), "minute"),
        3_600..86_400 => plural(seconds / 3_600, "hour"),
        _ => plural(seconds / 86_400, "day"),
    }
}

/// A user's snooze of one item episode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttentionSnooze {
    pub user_id: String,
    pub subject: String,
    pub episode: i64,
    /// The revision the user snoozed; a new one ends the snooze.
    pub revision: i64,
    /// `None` snoozes until the item changes.
    pub until: Option<Timestamp>,
    pub created_at: Timestamp,
}

impl AttentionSnooze {
    /// Whether this snooze still hides `item`.
    pub fn hides(&self, item: &AttentionItem, now: Timestamp) -> bool {
        self.subject == item.subject
            && self.episode == item.episode
            && self.revision == item.revision
            && item.resolved_at.is_none()
            && self.until.is_none_or(|until| until > now)
    }
}

/// How often a subscription's digest runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DigestCadence {
    /// Every day at `time`.
    Daily,
    /// Every week on `weekday` at `time`.
    Weekly,
    /// Soon after something new appears, coalesced and rate-limited.
    Immediate,
    #[serde(other)]
    Unknown,
}

/// Which projects a subscription covers. Instance items (System) are not tied to a project.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionScope {
    /// Every project the user can read, now and later.
    All,
    /// Only the listed projects.
    Only,
    /// Every readable project except the listed ones.
    Except,
    #[serde(other)]
    Unknown,
}

/// Where a subscription's digests go. The address or topic itself is the account's, set by the
/// operator in configuration; a subscription only chooses which of them it uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DigestDestination {
    /// The account's `email`, through the instance's SMTP server.
    Email,
    /// The account's `ntfy_topic`, on the instance's ntfy server.
    Ntfy,
    #[serde(other)]
    Unknown,
}

/// A user's digest subscription: a personal preference, kept across account reconciliation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttentionSubscription {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub destination: DigestDestination,
    pub cadence: DigestCadence,
    /// Local time of day in the user's time zone, `HH:MM`. Kept, unused, by immediate ones.
    pub time: String,
    /// ISO weekday of weekly digests: 1 is Monday, 7 is Sunday.
    pub weekday: Option<u8>,
    pub scope: SubscriptionScope,
    pub projects: Vec<String>,
    pub kinds: Vec<AttentionKind>,
    /// Remind about items that stay open every this many days, counted from the last accepted
    /// digest; none for no reminders.
    pub reminder_days: Option<u32>,
    /// Digests list only items new to the subscription or changed since it listed them, and
    /// point to the Attention page for the rest. Never with reminders.
    pub only_new: bool,
    pub enabled: bool,
    /// Increases with every change, so a stale form or batch can tell.
    pub version: i64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    /// The next scheduled run, computed in `next_run_timezone`.
    pub next_run_at: Option<Timestamp>,
    pub next_run_timezone: Option<String>,
    pub last_sent_at: Option<Timestamp>,
    /// The latest delivery failure, cleared by the next accepted message.
    pub last_error: Option<String>,
    pub last_error_at: Option<Timestamp>,
}

impl AttentionSubscription {
    /// Whether the subscription covers a project, before grants are applied.
    pub fn covers(&self, project: Option<&str>) -> bool {
        self.scope.covers(&self.projects, project)
    }
}

impl SubscriptionScope {
    /// Whether a scope with these listed projects includes items of `project` (none for instance
    /// items, which every scope includes).
    pub fn covers(self, projects: &[String], project: Option<&str>) -> bool {
        let Some(project) = project else {
            return true;
        };
        let listed = projects.iter().any(|p| p == project);
        match self {
            SubscriptionScope::All => true,
            SubscriptionScope::Only => listed,
            SubscriptionScope::Except => !listed,
            SubscriptionScope::Unknown => false,
        }
    }
}

/// The fields a user edits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscriptionSettings {
    pub name: String,
    pub destination: DigestDestination,
    pub cadence: DigestCadence,
    pub time: String,
    pub weekday: Option<u8>,
    pub scope: SubscriptionScope,
    pub projects: Vec<String>,
    pub kinds: Vec<AttentionKind>,
    pub reminder_days: Option<u32>,
    pub only_new: bool,
}

impl SubscriptionSettings {
    /// Whether items of `project` (none for instance items) are in scope.
    pub fn covers(&self, project: Option<&str>) -> bool {
        self.scope.covers(&self.projects, project)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DigestState {
    /// Waiting for its first or next attempt.
    Pending,
    /// The mail server accepted the message.
    Sent,
    /// Retries ran out or the server refused for good.
    Failed,
    /// Nothing new to say, or the subscription, account or address went away.
    Cancelled,
    #[serde(other)]
    Unknown,
}

/// One scheduled digest of a subscription. Its content is built again before every attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DigestBatch {
    pub id: String,
    pub subscription_id: String,
    pub user_id: String,
    /// The subscription version and address of the latest build.
    pub subscription_version: i64,
    pub destination: String,
    /// The scheduled run this batch serves.
    pub due_at: Timestamp,
    pub state: DigestState,
    pub attempts: u32,
    pub next_attempt_at: Option<Timestamp>,
    /// The latest failure, or why the batch was cancelled.
    pub note: Option<String>,
    /// Items listed and how many of them were new, in the latest build.
    pub items: u32,
    pub new_items: u32,
    /// The latest build was a reminder: nothing new, everything open listed again.
    pub reminder: bool,
    pub created_at: Timestamp,
    pub finished_at: Option<Timestamp>,
}

/// The revision of an item that a subscription delivered last.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveredItem {
    pub subject: String,
    pub episode: i64,
    pub revision: i64,
}

/// A repository that attention observes, with its schedule, listing watermarks and updater
/// health. Stored as JSON, so fields added later need defaults.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedRepository {
    /// `<forge>/<lowercased remote>`.
    pub key: String,
    pub forge: String,
    pub remote: String,
    /// The first successful listing. What happened before stays silent.
    pub enrolled_at: Option<Timestamp>,
    pub next_at: Timestamp,
    /// Forge time of the newest thread update seen; the next listing starts there.
    #[serde(default)]
    pub threads_watermark: Option<Timestamp>,
    /// When issues and pull requests were last listed, by ArtiDezi's clock. A change of state
    /// that listing did not show happened after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threads_listed_at: Option<Timestamp>,
    #[serde(default)]
    pub comments_watermark: Option<Timestamp>,
    #[serde(default)]
    pub last_full_at: Option<Timestamp>,
    #[serde(default)]
    pub renovate_checked_at: Option<Timestamp>,
    #[serde(default)]
    pub renovate: RenovateHealth,
    /// Threads that people commented on before any listing reported them, with when: once listed,
    /// their whole conversation is read.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub unlisted_comments: std::collections::BTreeMap<u64, Timestamp>,
    /// When people's activity here began to be observed, as for a repository enrolled then: the
    /// comment watermark and each thread's replies are kept from that time on. `None` while no
    /// watching project observes people; observing them again enrolls them afresh.
    #[serde(default)]
    pub people_enrolled_at: Option<Timestamp>,
}

/// What the latest Renovate check found. Problem texts are untrusted forge text.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenovateHealth {
    /// The open Dependency Dashboard issue, if one was found.
    #[serde(default)]
    pub dashboard: Option<u64>,
    /// The account whose activity `last_activity_at` is: the dashboard's author.
    #[serde(default)]
    pub author: Option<String>,
    /// The latest Renovate activity seen: the dashboard's last change, or the newest update to a
    /// pull request of the dashboard's author. Kept across checks while the author stays the
    /// same, so forgetting closed pull requests never moves it back.
    #[serde(default)]
    pub last_activity_at: Option<Timestamp>,
    /// An open issue in which Renovate asks for its configuration to be fixed.
    #[serde(default)]
    pub config_error: Option<u64>,
    #[serde(default)]
    pub config_error_since: Option<Timestamp>,
    /// Configuration problems listed under the dashboard's "Repository Problems".
    #[serde(default)]
    pub problems: Vec<String>,
}

/// One person's reply on an observed thread: a conversation comment or a submitted review.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadActivity {
    pub id: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub review: bool,
    pub at: Timestamp,
    pub login: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changes_requested: bool,
}

/// An issue or pull request of an observed repository. Titles are untrusted forge text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredThread {
    pub repository: String,
    pub number: u64,
    pub pull_request: bool,
    pub title: String,
    pub author: String,
    /// The forge marks the author as a bot or system account.
    pub author_bot: bool,
    pub open: bool,
    #[serde(default)]
    pub merged: bool,
    #[serde(default)]
    pub draft: bool,
    /// Pull requests: the branch they target, when a listing reported it.
    #[serde(default)]
    pub target_branch: Option<String>,
    /// Pull requests: the update time at which `target_branch` was last read. A later update may
    /// have retargeted it.
    #[serde(default)]
    pub target_read_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    #[serde(default)]
    pub closed_at: Option<Timestamp>,
    #[serde(default)]
    pub comments: u64,
    /// Open when people's activity in its repository began to be observed: its past stays silent.
    #[serde(default)]
    pub baseline: bool,
    /// Every reply since it opened is known. Baseline threads with comments start without it.
    #[serde(default)]
    pub history_known: bool,
    /// Its conversation is read again: comments made meanwhile may have been more than the
    /// repository's comment listing reports, or a listing reported fewer comments than before, so
    /// one was deleted. What was read before stays evidence until then.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history_due: bool,
    #[serde(default)]
    pub reopened_at: Option<Timestamp>,
    #[serde(default)]
    pub ready_at: Option<Timestamp>,
    /// Every reply recorded from accounts the forge does not mark as bots, in
    /// [`ThreadActivity::order`]. Nothing is summarized or dropped: see
    /// [`StoredThread::record_all`].
    #[serde(default)]
    pub activity: Vec<ThreadActivity>,
    /// More than [`StoredThread::REPLY_LIMIT`] replies were recorded: `activity` was dropped and
    /// the thread gives no item while it is kept.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replies_overflow: bool,
    /// Pull requests: the update time at which their reviews were last read.
    #[serde(default)]
    pub reviews_read_at: Option<Timestamp>,
    /// Pull requests: a complete listing asked for their reviews to be read again. What was read
    /// before stays evidence until then.
    #[serde(default)]
    pub reviews_due: bool,
    /// Complete open listings in a row that did not include this open thread.
    #[serde(default)]
    pub missing_from_full: u8,
    /// Reads of this thread alone that failed, by read (`comments`, `reviews` or `target`). Each
    /// is retried on its own schedule while other threads are read.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub read_failures: std::collections::BTreeMap<String, ReadFailure>,
    /// Renovate dashboard and configuration issues only: the problems section of the body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

/// Failed reads of one thread in a row, and when to try again. The detail is trusted text from
/// the forge adapter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadFailure {
    pub failures: u32,
    pub retry_at: Timestamp,
    #[serde(default)]
    pub detail: String,
}

impl StoredThread {
    /// Whether the read named `read` of this thread may be tried at `now`.
    pub fn read_due(&self, read: &str, now: Timestamp) -> bool {
        self.read_failures
            .get(read)
            .is_none_or(|failure| failure.retry_at <= now)
    }

    /// Replies kept per thread at most. A thread with more gives no item; see
    /// [`StoredThread::record_all`].
    pub const REPLY_LIMIT: usize = 500;

    /// Where the replies that classification considers begin: the latest of opening, reopening
    /// and leaving draft. Replies before it are over.
    pub fn boundary(&self) -> Timestamp {
        self.created_at
            .max(self.reopened_at.unwrap_or(self.created_at))
            .max(self.ready_at.unwrap_or(self.created_at))
    }

    /// Adds or updates a reply. See [`StoredThread::record_all`].
    pub fn record(&mut self, activity: ThreadActivity) {
        self.record_all([activity]);
    }

    /// Adds or updates replies read together, in any order. Listings repeat replies; a reply
    /// read again replaces its earlier copy.
    ///
    /// Invariant: `activity` holds exactly the replies recorded so far, each once (by ID and
    /// whether it is a review), less those a complete listing no longer reports (see
    /// [`StoredThread::replace_reviews`] and [`StoredThread::replace_comments`]). Nothing is
    /// summarized, so [`StoredThread::replies`] computes from the whole recorded history at every
    /// call, and its result does not depend on the order or the passes in which replies arrived,
    /// on when a reopening or readiness became known, or on one stream being read ahead of the
    /// other. A thread that would keep more than [`Self::REPLY_LIMIT`] replies drops them and is
    /// marked `replies_overflow` instead: it gives no item rather than one derived from part of
    /// its history, and records nothing more while it is kept.
    pub fn record_all(&mut self, activities: impl IntoIterator<Item = ThreadActivity>) {
        if self.replies_overflow {
            return;
        }
        for activity in activities {
            match self
                .activity
                .iter_mut()
                .find(|known| known.id == activity.id && known.review == activity.review)
            {
                Some(known) => *known = activity,
                None => self.activity.push(activity),
            }
        }
        self.activity.sort_by_key(ThreadActivity::order);
        if self.activity.len() > Self::REPLY_LIMIT {
            self.activity = Vec::new();
            self.replies_overflow = true;
        }
    }

    /// Replaces every review with those of a review listing, which reports every review of the
    /// pull request: one dismissed or deleted since is no reply any more.
    pub fn replace_reviews(&mut self, reviews: impl IntoIterator<Item = ThreadActivity>) {
        self.activity.retain(|activity| !activity.review);
        self.record_all(reviews);
    }

    /// Replaces every conversation comment with those of a read of the thread's whole
    /// conversation: one deleted since is no reply any more.
    pub fn replace_comments(&mut self, comments: impl IntoIterator<Item = ThreadActivity>) {
        self.activity.retain(|activity| activity.review);
        self.record_all(comments);
    }

    /// The state of the replies since [`StoredThread::boundary`] that `counts`, which tells
    /// people from accounts that act automatically, computed from every recorded reply in time
    /// order.
    pub fn replies(&self, counts: impl Fn(&ThreadActivity) -> bool) -> ReplyState {
        let boundary = self.boundary();
        let mut state = ReplyState::default();
        for activity in &self.activity {
            if activity.at >= boundary && counts(activity) {
                state.step(activity, &self.author);
            }
        }
        state
    }
}

impl ThreadActivity {
    /// The order replies are kept and read in.
    pub fn order(&self) -> (Timestamp, u64, bool) {
        (self.at, self.id, self.review)
    }
}

/// What classification needs of a thread's replies, read in time order since its boundary.
///
/// On a pull request from a bot, a run of replies by one person asks for someone else; a reply
/// by a different person answers it, and the next reply by someone else after that asks again.
/// Follow-ups within a run neither answer nor ask, but a change request always asks: it starts a
/// request of its own when nothing is waiting, and marks a waiting one.
///
/// On a thread from a person, the latest reply by someone else answers, and the author's first
/// reply after it waits for an answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplyState {
    /// Who replied last.
    pub last_login: Option<String>,
    /// Pull requests from bots: the request waiting for someone else's reply.
    pub pending: Option<PendingRequest>,
    /// Threads from people: the latest reply by someone other than the author.
    pub answered_at: Option<Timestamp>,
    /// Threads from people: the author's first reply after `answered_at`.
    pub author_since: Option<Timestamp>,
}

/// A request waiting for someone else's reply: since its first reply, and whether any of its
/// replies requested changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingRequest {
    pub since: Timestamp,
    pub changes_requested: bool,
}

impl ReplyState {
    /// Continues with the next reply in time order on a thread by `author`.
    pub fn step(&mut self, activity: &ThreadActivity, author: &str) {
        let same = |login: &str| login.eq_ignore_ascii_case(&activity.login);
        if same(author) {
            self.author_since.get_or_insert(activity.at);
        } else {
            self.answered_at = Some(activity.at);
            self.author_since = None;
        }
        let follow_up = self.last_login.as_deref().is_some_and(same);
        self.last_login = Some(activity.login.clone());
        self.pending = match self.pending {
            Some(mut pending) if follow_up => {
                pending.changes_requested |= activity.changes_requested;
                Some(pending)
            }
            None if follow_up && !activity.changes_requested => None,
            // Someone else answering ends a request, unless they request changes themselves.
            Some(_) if !activity.changes_requested => None,
            _ => Some(PendingRequest {
                since: activity.at,
                changes_requested: activity.changes_requested,
            }),
        };
    }
}

/// How well one kind of observation of a repository works.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalStatus {
    /// The latest attempt succeeded.
    Current,
    /// Succeeded, but enrollment is still reading history that its items depend on.
    CatchingUp,
    /// Read, but what it looks for was not found, such as a Renovate dashboard.
    Unknown,
    /// This forge or its credentials cannot provide it.
    Unsupported,
    /// The latest attempt failed; `last_success_at` says how old the evidence is.
    Failing,
    /// Not read, because no project watching the repository asks for it, such as comments and
    /// reviews while none observes people. `last_success_at` says when it was last read.
    NotObserved,
    #[serde(other)]
    Other,
}

/// Freshness of one kind of observation of one repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservationSignal {
    pub repository: String,
    /// `threads`, `comments`, `reviews` or `renovate`.
    pub signal: String,
    pub status: SignalStatus,
    pub enrolled_at: Timestamp,
    pub last_attempt_at: Timestamp,
    pub last_success_at: Option<Timestamp>,
    /// Trusted explanation of the status, such as an error from the forge adapter.
    pub detail: Option<String>,
}

/// Where an attempt's improvement findings document stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingsState {
    /// Offered by the worker; the attempt's result is not accepted yet.
    Received,
    /// The result was accepted; waiting for processing.
    Pending,
    /// The result was accepted without a document.
    Missing,
    Processed,
    /// Dropped as a whole; `reason` says why.
    Rejected,
    /// The accepted outcome reports no improvements.
    Ignored,
}

impl FindingsState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Received => "received",
            Self::Pending => "pending",
            Self::Missing => "missing",
            Self::Processed => "processed",
            Self::Rejected => "rejected",
            Self::Ignored => "ignored",
        }
    }
}

/// The improvement reporter's cached listing of a label's open issues in one repository; see
/// migrations `0027_improvement_issue_snapshots.sql` and
/// `0029_improvement_issue_snapshot_identity.sql`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImprovementIssueSnapshot {
    pub forge: String,
    /// Lowercased.
    pub remote: String,
    pub label: String,
    /// The login `opened_by_artidezi` was judged for.
    pub bot_login: String,
    /// The provider of the forge instance the listing was taken from, as configured (for example
    /// `github`); empty for listings stored before it was recorded.
    pub provider: String,
    /// The API base URL of that instance, without a trailing slash; empty for listings stored
    /// before it was recorded.
    pub api_base_url: String,
    /// Newest first, bounded per repository. `None` until a listing succeeded.
    pub issues: Option<Vec<artidezi_contract::improvements::SnapshotIssue>>,
    /// Open labelled issues left out of `issues`.
    pub omitted: u32,
    /// Labelled issues that closed recently without a fix ArtiDezi knows of, newest closed first,
    /// bounded per repository. `None` until a listing with them succeeded; a listing counts as
    /// complete only with both.
    pub closed_issues: Option<Vec<artidezi_contract::improvements::SnapshotIssue>>,
    /// Such closed issues left out of `closed_issues`.
    pub closed_omitted: u32,
    /// When the last complete listing started.
    pub listed_at: Option<Timestamp>,
    /// When the last listing started, successful or not.
    pub attempted_at: Timestamp,
    /// Why the last listing failed; cleared by a success.
    pub failure: Option<String>,
    /// The next reporting pass lists again, whatever the age.
    pub refresh_due: bool,
}

/// The findings document of one attempt whose job offered improvements.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImprovementFindings {
    pub attempt_id: String,
    pub task_id: String,
    pub document: Option<ArtifactRef>,
    pub state: FindingsState,
    pub reason: Option<String>,
    pub received_at: Option<Timestamp>,
    pub updated_at: Timestamp,
}

/// Whether ArtiDezi may fix an improvement issue or only reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImprovementIssueKind {
    /// In a read_write repository of the project.
    Fix,
    /// In a read_only repository listed in `report_repositories`.
    ReportOnly,
}

/// The kind of finding a row was made from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImprovementEntry {
    New,
    /// Names an issue of the job's snapshot.
    Covered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImprovementIssueState {
    /// Waiting for its assessment's verdict to be delivered, or for a retry.
    Pending,
    /// Found by a dry-run assessment; recorded on the task only.
    WouldOpen,
    /// ArtiDezi opened the issue: `issue_number` and `issue_url` name it.
    Open,
    /// A `covered` entry, settled: its new evidence was commented on ArtiDezi's issue, or there
    /// was nothing to write.
    Covered,
    /// An open issue with the label already had exactly this title.
    DuplicateTitle,
    /// A recently closed issue with the label had exactly this title, and the finding did not
    /// raise it again.
    ClosedTitle,
    /// The assessment's task retired before its verdict was delivered.
    Superseded,
    /// Current configuration no longer granted the write.
    Refused,
    /// The forge refused the write, or temporary failures used up the retries.
    Failed,
    /// The finding's marker is on a forge item that does not match the plan; a person decides.
    Conflict,
    /// ArtiDezi's issue was closed.
    Closed,
    /// ArtiDezi's issue is open but no longer carries the label.
    Unlabelled,
    /// ArtiDezi's issue was deleted or moved to another repository.
    Gone,
}

impl ImprovementIssueState {
    /// The issue ended: fix scheduling stops for good and the row's fixes are retired.
    pub fn issue_ended(self) -> bool {
        matches!(self, Self::Closed | Self::Unlabelled | Self::Gone)
    }
}

/// How the delivery of the change an improvement was found on settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixGate {
    /// An adaptation or the source itself was merged.
    Landed,
    /// The source closed unmerged and no adaptation was merged.
    NotLanded,
}

/// An issue number recorded for an improvement row, with where it belongs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImprovementIssueNumber {
    pub forge: String,
    pub remote: String,
    pub number: u64,
    /// The assessment, whose policy froze the issue's forge instance.
    pub task_id: String,
    pub repository_id: String,
}

/// One accepted finding, keyed by its immutable finding ID `<attempt id>:<index>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImprovementIssue {
    pub finding_id: String,
    pub task_id: String,
    pub attempt_id: String,
    pub entry_index: u32,
    pub project: String,
    pub repository_id: String,
    pub forge: String,
    pub forge_api_base_url: Option<String>,
    pub forge_bot_login: Option<String>,
    pub remote: String,
    pub kind: ImprovementIssueKind,
    pub entry: ImprovementEntry,
    pub covered_issue: Option<u64>,
    pub title: Option<String>,
    pub state: ImprovementIssueState,
    pub issue_number: Option<u64>,
    pub issue_url: Option<String>,
    pub retry_count: u32,
    /// When a pending row whose last write failed temporarily may try again.
    pub next_attempt_at: Option<Timestamp>,
    /// A fix PR of this row was closed unmerged; no fix task starts until someone tries again.
    pub declined: bool,
    /// The row's current fix task, if one was admitted.
    pub fix_task_id: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    /// Set once the assessed change's delivery settled; fixes wait for it.
    pub gate: Option<FixGate>,
    /// When the row joined the admission queue; rows that share it form one batch.
    pub fix_queued_at: Option<Timestamp>,
    /// A fix PR merged: fix scheduling has ended for good.
    pub fixed: bool,
    /// A pending close of the issue, with the comment that precedes it.
    pub close_comment: Option<String>,
    /// The last time reconciliation read the issue, and what it found when that was not plain.
    pub observed_at: Option<Timestamp>,
    pub observation: Option<String>,
}

impl ImprovementIssue {
    pub fn finding_id(attempt_id: &str, index: u32) -> String {
        format!("{attempt_id}:{index}")
    }
}

/// A state change of one improvement issue row and the event that records it.
#[derive(Clone, Debug, PartialEq)]
pub struct ImprovementIssueChange {
    pub state: ImprovementIssueState,
    /// The issue's number and URL, when the change learns them.
    pub issue: Option<(u64, String)>,
    /// Replaces the retry count when set.
    pub retry_count: Option<u32>,
    /// When a pending row may try again; cleared otherwise.
    pub next_attempt_at: Option<Timestamp>,
    pub event: String,
    /// The event's payload; the finding ID is added to it.
    pub payload: serde_json::Value,
}

/// A change of a row's fix fields and the event that records it on the assessing task.
#[derive(Clone, Debug, PartialEq)]
pub struct FixRowChange {
    /// Sets `fixed`; it is never cleared.
    pub fixed: bool,
    pub declined: Option<bool>,
    /// Replaces the pending issue close (`Some(None)` clears it) and restarts its retries.
    pub close_comment: Option<Option<String>>,
    pub observation: Option<String>,
    pub actor: String,
    pub event: String,
    /// The event's payload; the finding ID is added to it.
    pub payload: serde_json::Value,
}

impl FixRowChange {
    /// A change that only records `event`.
    pub fn event(event: &str, payload: serde_json::Value) -> Self {
        Self {
            fixed: false,
            declined: None,
            close_comment: None,
            observation: None,
            actor: "orchestrator".into(),
            event: event.into(),
            payload,
        }
    }
}

/// An issue as the improvement reporter read it for a fix row waiting for admission; admission
/// freezes it into the fix task. Forge text is untrusted and already bounded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixContext {
    pub url: String,
    pub title: String,
    pub body: String,
    /// The latest comments, oldest first.
    pub comments: Vec<FixContextComment>,
    /// How many comments the issue has.
    pub total_comments: u64,
    /// Set when the issue is open and labelled but no longer the one ArtiDezi opened for the
    /// row: why. Admission leaves such a row out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreign: Option<String>,
}

/// The improvement reporter's confirmation of a fix row's issue for one attempt of its fix task:
/// the issue was still open, labelled and the planned issue by the bot with the marker, or why it
/// no longer is ArtiDezi's. An issue that ended ends the row instead.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixConfirmation {
    pub task_id: String,
    pub attempt_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreign: Option<String>,
}

/// The improvement reporter's last attempt to confirm a fix row's issue for its fix task. A
/// successful read clears the failure fields; while reads keep failing they say since when, how
/// many failed, why the last one did and when the next is due.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixConfirmationAttempt {
    pub task_id: String,
    /// When the attempt's read started.
    pub at: Timestamp,
    /// When the current run of failed reads began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failing_since: Option<Timestamp>,
    /// Failed reads in a row.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// No read before this, after a failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_at: Option<Timestamp>,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl FixConfirmationAttempt {
    /// A read that confirmed the issue, or found it no longer ArtiDezi's.
    pub fn succeeded(task_id: &str, at: Timestamp) -> Self {
        Self {
            task_id: task_id.to_owned(),
            at,
            failing_since: None,
            failures: 0,
            error: None,
            next_at: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixContextComment {
    pub author: String,
    pub created_at: Timestamp,
    pub body: String,
}

/// A fix PR's observed terminal state and what follows from it, stored together; see
/// `Db::record_fix_pr_outcome`.
#[derive(Clone, Debug)]
pub struct FixPrOutcome {
    /// The PR's receipt in its new state.
    pub merge_request: PublishedMergeRequest,
    pub attempt_id: Option<String>,
    /// The event on the fix task, such as `merge_request.merged`.
    pub event: String,
    pub payload: serde_json::Value,
    /// The change of the row (finding ID) the fix task fixes, if the outcome changes it.
    pub row: Option<(String, FixRowChange)>,
    /// The fix task's new state and the actor, if the outcome ends the task.
    pub task_state: Option<(TaskState, String)>,
}

/// How processing settles a pending findings document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FindingsSettlement {
    /// Accepted; one row per finding.
    Processed(Vec<ImprovementIssue>),
    Rejected(String),
    Ignored(String),
}
