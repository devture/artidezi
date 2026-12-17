// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Provider-neutral forge access. The orchestrator is the only party that ever talks to a forge;
//! the agent gets snapshots without remotes.
//!
//! Vocabulary is provider-neutral: merge request, not pull request.

mod ci_log;
pub mod fake;
pub mod forgejo;
pub mod github;

use artidezi_contract::time::Timestamp;
use std::collections::{BTreeMap, BTreeSet};

use artidezi_contract::common::CommitSha;
use artidezi_git::cache::HttpsCredentials;

#[derive(Debug, thiserror::Error)]
pub enum ForgeError {
    #[error("GitHub credential was rejected or expired; verify the App installation and key")]
    AuthenticationRejected,
    #[error("GitHub permission/rate limit: retry after {retry_at}")]
    RetryAfter {
        retry_at: Timestamp,
        cause: RetryCause,
    },
    /// The forge could not be reached or failed on its side. A write may still have been applied.
    #[error("{0}")]
    Temporary(String),
    #[error("{entity} {id} not found")]
    NotFound { entity: &'static str, id: String },
    #[error("head moved: expected {expected}, found {actual}")]
    HeadMoved {
        expected: CommitSha,
        actual: CommitSha,
    },
    #[error("merge request {0} is not mergeable: {1}")]
    NotMergeable(u64, String),
    #[error("git error: {0}")]
    Git(#[from] artidezi_git::GitError),
    #[error("libgit2 error: {0}")]
    Git2(#[from] git2::Error),
    /// The adapter or this forge cannot provide what was asked; retrying does not help.
    #[error("{0}")]
    Unsupported(String),
    /// A listing reports more entries than one read accepts. Asking the same again soon gives
    /// the same answer; a narrower read may not.
    #[error("{0}")]
    TooLarge(String),
    /// The caller's [`Deadline`] passed before the forge answered. A write may still have been
    /// applied.
    #[error("the request's deadline passed before the forge answered")]
    DeadlineExceeded,
    /// The caller stopped its requests (see [`Deadline::with_stop`]) before this one was sent.
    /// Nothing was sent for it, though earlier requests of the same call may have been.
    #[error("the caller stopped its forge requests before this one was sent")]
    Stopped,
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, ForgeError>;

/// Why a forge request has to wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryCause {
    RateLimit,
    /// Refused without an advised wait. GitHub reports missing permissions with the same status.
    Refused,
    /// An earlier request's answer still applies; nothing was sent.
    Backoff,
}

impl ForgeError {
    /// Whether the same operation can succeed later without anyone changing anything.
    pub fn is_temporary(&self) -> bool {
        matches!(
            self,
            Self::Temporary(_)
                | Self::DeadlineExceeded
                | Self::Stopped
                | Self::RetryAfter {
                    cause: RetryCause::RateLimit | RetryCause::Backoff,
                    ..
                }
                | Self::Git(artidezi_git::GitError::Temporary(_))
        )
    }
}

/// When a caller's forge requests must have ended, and optionally when its caller stopped them.
/// Adapters that support it shorten each request's timeout to what remains and check it
/// immediately before every request they send, token renewals and the reads a write makes first
/// included, so a paged listing stops between pages and a write never follows a stop;
/// [`Deadline::NONE`] keeps their usual timeouts.
#[derive(Clone, Default)]
pub struct Deadline {
    at: Option<std::time::Instant>,
    stop: Option<StopCheck>,
}

/// Whether a caller stopped its requests; see [`Deadline::with_stop`].
type StopCheck = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

impl std::fmt::Debug for Deadline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Deadline")
            .field("at", &self.at)
            .field("stop", &self.stop.is_some())
            .finish()
    }
}

impl Deadline {
    pub const NONE: Self = Self {
        at: None,
        stop: None,
    };

    pub fn at(at: std::time::Instant) -> Self {
        Self {
            at: Some(at),
            stop: None,
        }
    }

    /// The same deadline, whose requests are also refused with [`ForgeError::Stopped`] once
    /// `stop` returns true. It is asked immediately before every request.
    pub fn with_stop(self, stop: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            stop: Some(std::sync::Arc::new(stop)),
            ..self
        }
    }

    pub fn passed(&self) -> bool {
        self.at.is_some_and(|at| std::time::Instant::now() >= at)
    }

    /// An error once the deadline passed or the caller stopped.
    pub fn check(&self) -> Result<()> {
        if self.passed() {
            return Err(ForgeError::DeadlineExceeded);
        }
        if self.stop.as_ref().is_some_and(|stop| stop()) {
            return Err(ForgeError::Stopped);
        }
        Ok(())
    }

    /// The timeout of the next request: `limit`, or less when the deadline is nearer; an error
    /// once it passed or the caller stopped, so that no request starts. Call it immediately
    /// before each request.
    pub fn timeout(&self, limit: std::time::Duration) -> Result<std::time::Duration> {
        self.check()?;
        let Some(at) = self.at else {
            return Ok(limit);
        };
        let left = at.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(ForgeError::DeadlineExceeded);
        }
        Ok(left.min(limit))
    }

    /// `result`, with a failure after the deadline passed reported as [`ForgeError::DeadlineExceeded`]:
    /// a request it cut short otherwise fails like a lost connection. A backoff stays itself.
    pub fn bound<T>(&self, result: Result<T>) -> Result<T> {
        match result {
            Err(error) if self.passed() && !matches!(error, ForgeError::RetryAfter { .. }) => {
                Err(ForgeError::DeadlineExceeded)
            }
            result => result,
        }
    }
}

/// HTTP statuses that report a failure on the server's side or a request for patience.
fn temporary_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500..=599)
}

/// Whether a request failed on the way: unreachable host, timeout or dropped connection.
fn connection_failed(error: &ureq::Error) -> bool {
    match error {
        ureq::Error::Timeout(_)
        | ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::Protocol(_) => true,
        // Invalid certificates surface as malformed data rather than as a lost connection.
        ureq::Error::Io(error) => error.kind() != std::io::ErrorKind::InvalidData,
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeRequestState {
    Open,
    Merged,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChecksState {
    /// No commit statuses or check runs have been reported for this head.
    Absent,
    /// At least one reported check is still running.
    Pending,
    /// All reported checks finished, but none passed or failed (for example, all were skipped).
    Inconclusive,
    Success,
    Failure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckResultKind {
    CommitStatus,
    CheckRun,
}

/// One provider-reported result associated with the merge-request head. Names and states are
/// untrusted repository/forge data; consumers must not treat them as instructions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckResult {
    pub kind: CheckResultKind,
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
}

/// A bounded, sanitized excerpt from one exact Actions job. Its text remains untrusted data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CiJobLog {
    pub name: String,
    pub job_id: Option<u64>,
    pub run_id: Option<u64>,
    pub run_attempt: Option<u64>,
    pub outcome: CiLogOutcome,
    pub captured_at: Timestamp,
    pub raw_bytes: u64,
    pub sanitized_bytes: u64,
    pub truncated: bool,
    pub excerpt: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CiLogOutcome {
    Available,
    Pending,
    UnsupportedProvider,
    PermissionDenied,
    MissingOrInaccessible,
    TooLarge,
    FetchFailed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeRequestInfo {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub body: String,
    pub author_login: String,
    pub source_branch: String,
    pub target_branch: String,
    pub head_commit: CommitSha,
    /// The commit a merge produced on the target branch, once merged.
    pub merge_commit: Option<CommitSha>,
    pub state: MergeRequestState,
    pub draft: bool,
    pub checks: ChecksState,
    /// Complete normalized result names/states when the adapter supports them. `Some([])` means the
    /// provider was queried successfully but reported no results; `None` means details unavailable.
    pub check_results: Option<Vec<CheckResult>>,
}

/// Fields sufficient to route an open pull request before fetching its mutable details and checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeRequestSummary {
    pub number: u64,
    pub title: String,
    pub author_login: String,
    pub source_branch: String,
    pub target_branch: String,
    pub head_commit: CommitSha,
    pub draft: bool,
}

impl From<&MergeRequestInfo> for MergeRequestSummary {
    fn from(pull: &MergeRequestInfo) -> Self {
        Self {
            number: pull.number,
            title: pull.title.clone(),
            author_login: pull.author_login.clone(),
            source_branch: pull.source_branch.clone(),
            target_branch: pull.target_branch.clone(),
            head_commit: pull.head_commit.clone(),
            draft: pull.draft,
        }
    }
}

/// A discovery listing may include full details, or defer them until a source needs inspection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeRequestListing {
    pub summary: MergeRequestSummary,
    pub details: Option<MergeRequestInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewMergeRequest {
    pub title: String,
    pub body: String,
    pub source_branch: String,
    pub target_branch: String,
    pub draft: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeMethod {
    /// Fast-forward or merge commit as the forge decides; used for untouched Renovate merges.
    Merge,
    /// Rebase-and-merge, preserving individual commits.
    Rebase,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MergeRequestReview {
    #[serde(default)]
    pub state: ReviewState,
    pub id: u64,
    pub author_login: String,
    pub head_commit: CommitSha,
    pub body: String,
    /// When the review was submitted, where the forge says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_at: Option<Timestamp>,
    /// The forge itself marks the reviewer as a bot or system account.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub author_bot: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    #[default]
    Commented,
    Approved,
    ChangesRequested,
    Dismissed,
    Other,
}

/// Someone acting on a forge. `bot` is set only from the forge's own mark (GitHub's `Bot` type,
/// Gitea's `Bot` user type, or a system account such as Forgejo's Actions user); callers add
/// configured automation accounts on top.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Actor {
    pub login: String,
    pub bot: bool,
}

/// An issue or pull request as a repository listing reports it, for attention observation.
/// Titles and bodies are untrusted forge text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedThread {
    pub number: u64,
    pub pull_request: bool,
    pub title: String,
    pub body: String,
    pub author: Actor,
    pub open: bool,
    pub merged: bool,
    /// Pull requests only: a draft, or on Forgejo and Gitea a work-in-progress title prefix.
    pub draft: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub closed_at: Option<Timestamp>,
    /// Conversation comments, not reviews.
    pub comments: u64,
}

/// A conversation comment on an issue or pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedComment {
    pub id: u64,
    /// The issue or pull request it belongs to.
    pub number: u64,
    pub author: Actor,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// An issue as the forge reports it, for improvement reporting. Titles, bodies and labels are
/// untrusted forge text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issue {
    pub number: u64,
    /// The issue's web page.
    pub url: String,
    pub title: String,
    pub body: String,
    pub author: Actor,
    pub labels: Vec<String>,
    pub state: IssueState,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl Issue {
    /// Whether the issue carries `label`. Label names compare ignoring case, as GitHub matches
    /// them.
    pub fn has_label(&self, label: &str) -> bool {
        self.labels
            .iter()
            .any(|name| name.to_lowercase() == label.to_lowercase())
    }

    /// When the issue closed, if it is closed.
    pub fn closed_at(&self) -> Option<Timestamp> {
        match self.state {
            IssueState::Open => None,
            IssueState::Closed { at } => Some(at),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueState {
    Open,
    /// `at` is the forge's closing time, or its last update time when it reports none.
    Closed {
        at: Timestamp,
    },
}

/// One read of a single issue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IssueLookup {
    Found(Issue),
    /// The repository is readable but the issue does not exist there any more: deleted, or moved
    /// to another repository.
    Gone,
    /// The forge refuses to show the issue to ArtiDezi. Asking again later may succeed.
    Inaccessible(String),
}

/// An issue ArtiDezi opens, with its one label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewIssue {
    pub title: String,
    pub body: String,
    pub label: String,
}

/// A conversation comment on an issue, with its body. The body is untrusted forge text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueComment {
    pub id: u64,
    /// The issue it belongs to.
    pub number: u64,
    pub url: String,
    pub author: Actor,
    pub body: String,
    pub created_at: Timestamp,
}

/// The latest conversation comments of an issue, oldest first, and how many it has in total.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LatestIssueComments {
    pub comments: Vec<IssueComment>,
    pub total: u64,
}

impl LatestIssueComments {
    /// The last `limit` of a complete listing, oldest first.
    pub fn of(mut all: Vec<IssueComment>, limit: usize) -> Self {
        let total = all.len() as u64;
        all.drain(..all.len().saturating_sub(limit));
        Self {
            comments: all,
            total,
        }
    }
}

/// Lowercased repositories where an adapter may write issues: open them with their label, create
/// that label, comment on and close ArtiDezi's own issues. Empty refuses every issue write.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IssueWriteRepositories(BTreeSet<String>);

impl IssueWriteRepositories {
    pub fn permits(&self, remote: &str) -> bool {
        self.0.contains(&remote.to_lowercase())
    }

    pub fn remotes(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }

    /// Refuses a write to `remote` before anything is sent.
    pub(crate) fn require(&self, remote: &str) -> Result<()> {
        if self.permits(remote) {
            Ok(())
        } else {
            Err(ForgeError::Other(format!(
                "issue writes to {remote} are not granted by the current configuration"
            )))
        }
    }
}

impl FromIterator<String> for IssueWriteRepositories {
    fn from_iter<I: IntoIterator<Item = String>>(remotes: I) -> Self {
        Self(remotes.into_iter().map(|r| r.to_lowercase()).collect())
    }
}

/// Refuses to comment on or close an issue that ArtiDezi did not open.
pub(crate) fn require_own_issue(issue: &Issue, bot_login: &str) -> Result<()> {
    if issue.author.login.eq_ignore_ascii_case(bot_login) {
        Ok(())
    } else {
        Err(ForgeError::Other(format!(
            "issue #{} was not opened by ArtiDezi; refusing to write to it",
            issue.number
        )))
    }
}

/// Percent-encodes everything but unreserved characters, for one path segment or query value.
pub(crate) fn encode_component(value: &str) -> String {
    value
        .bytes()
        .map(|c| {
            if c.is_ascii_alphanumeric() || b"-_.~".contains(&c) {
                (c as char).to_string()
            } else {
                format!("%{c:02X}")
            }
        })
        .collect()
}

/// What an adapter can observe for attention. Providers differ, so each adapter declares it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ObservationSupport {
    /// Issue and pull request listings, incremental by update time, and conversation comments.
    pub threads: bool,
    /// Unchanged listings are answered from a cached copy through conditional requests.
    pub conditional_requests: bool,
}

/// Whether a login names a system account rather than a person, by the conventions every
/// provider shares: GitHub App accounts end in `[bot]`.
pub fn bot_login_suffix(login: &str) -> bool {
    login.to_ascii_lowercase().ends_with("[bot]")
}

/// A time for a `since` query parameter: UTC, whole seconds and a `Z`, so that no `+` needs
/// escaping. Truncating only moves it earlier, and listings from it include their start.
pub(crate) fn query_time(at: Timestamp) -> String {
    at.as_jiff().strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// The start of `at`'s UTC day as a query time: a cutoff that stays the same all day, so repeated
/// listings request the same URL and conditional requests can reuse earlier responses. Callers
/// filter by the exact time themselves.
pub(crate) fn query_day(at: Timestamp) -> String {
    at.as_jiff().strftime("%Y-%m-%dT00:00:00Z").to_string()
}

/// The issue or pull request number at the end of an API or web URL.
pub(crate) fn number_from_url(url: &str) -> Option<u64> {
    url.trim_end_matches('/')
        .rsplit('/')
        .next()?
        .parse()
        .ok()
        .filter(|n| *n > 0)
}

/// The exact open proposal a caller intends to close.
#[derive(Clone, Copy, Debug)]
pub struct ExpectedProposal<'a> {
    pub number: u64,
    pub source_branch: &'a str,
    pub target_branch: &'a str,
    pub head: &'a CommitSha,
}
impl ExpectedProposal<'_> {
    /// Whether `info` is still this bot's unchanged, open proposal.
    pub fn matches(&self, info: &MergeRequestInfo, bot_login: &str) -> bool {
        info.number == self.number
            && info.author_login == bot_login
            && self.source_branch.starts_with("artidezi/")
            && info.source_branch == self.source_branch
            && info.target_branch == self.target_branch
            && info.head_commit == *self.head
            && info.state == MergeRequestState::Open
    }
}

/// The exact open source pull request (someone else's) a merge handler means to close because its
/// target already contains its head.
#[derive(Clone, Copy, Debug)]
pub struct ExpectedSource<'a> {
    pub number: u64,
    pub author: &'a str,
    pub source_branch: &'a str,
    pub target_branch: &'a str,
    pub head: &'a CommitSha,
    /// The target branch's commit that the caller found to contain `head`; a target that moved
    /// since is refused.
    pub target: &'a CommitSha,
}

impl ExpectedSource<'_> {
    /// Whether `info` is still this unchanged, open source pull request.
    pub fn matches(&self, info: &MergeRequestInfo) -> bool {
        info.number == self.number
            && info.author_login == self.author
            && info.source_branch == self.source_branch
            && info.target_branch == self.target_branch
            && info.head_commit == *self.head
            && info.state == MergeRequestState::Open
    }
}

/// Which authors' pull requests a merge handler names, as the adapter enforces it.
#[derive(Clone, Debug)]
pub enum MergeAuthor {
    /// A `catch_all` handler: every author.
    Any,
    /// One exact login, compared ignoring case.
    Login(String),
    /// A pattern that must already match the whole login, ignoring case, as the configuration
    /// compiles `author_regex`.
    Pattern(regex::Regex),
}

/// Per repository, the authors whose unchanged pull requests a source merge may merge. A
/// repository absent here gets no source merges at all.
#[derive(Clone, Debug, Default)]
pub struct SourceMergeAuthors(BTreeMap<String, Vec<MergeAuthor>>);

impl SourceMergeAuthors {
    pub fn allow(&mut self, remote: &str, author: MergeAuthor) {
        self.0
            .entry(remote.to_lowercase())
            .or_default()
            .push(author);
    }

    pub fn remotes(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    pub fn covers(&self, remote: &str) -> bool {
        self.0.contains_key(&remote.to_lowercase())
    }

    pub fn permits(&self, remote: &str, login: &str) -> bool {
        self.0
            .get(&remote.to_lowercase())
            .into_iter()
            .flatten()
            .any(|author| match author {
                MergeAuthor::Any => true,
                MergeAuthor::Login(name) => name.eq_ignore_ascii_case(login),
                MergeAuthor::Pattern(pattern) => pattern.is_match(login),
            })
    }
}

/// Per repository, the authors whose unchanged pull requests a source action may approve or merge
/// when the forge reports no checks at all for the head. Empty unless a handler opts in with
/// `safe_verdict_checks: passing_or_none`; it never lets anything act on skipped, running or
/// failed checks.
#[derive(Clone, Debug, Default)]
pub struct SourceActionsWithoutChecks {
    pub approvals: SourceMergeAuthors,
    pub merges: SourceMergeAuthors,
}

/// Whether the head's current checks let a source action proceed: they passed, or none were
/// reported and the configuration explicitly accepts that for this author.
pub fn source_checks_permit(checks: ChecksState, without_checks_allowed: bool) -> bool {
    checks == ChecksState::Success || (without_checks_allowed && checks == ChecksState::Absent)
}

/// Exact `(remote, login)` pairs.
impl FromIterator<(String, String)> for SourceMergeAuthors {
    fn from_iter<I: IntoIterator<Item = (String, String)>>(pairs: I) -> Self {
        let mut authors = Self::default();
        for (remote, login) in pairs {
            authors.allow(&remote, MergeAuthor::Login(login));
        }
        authors
    }
}

pub trait ForgeAdapter: Send + Sync {
    /// Repository paths that define what this forge's CI runs. Publishing a change under any of
    /// them needs human authorization. Required, so that a new adapter has to decide.
    fn protected_paths(&self) -> &'static [&'static str];
    /// Whether `result` is a failure whose job log `ci_job_logs` may be able to collect: a failed
    /// check run by default.
    fn ci_log_candidate(&self, result: &CheckResult) -> bool {
        result.kind == CheckResultKind::CheckRun
            && result.status == "completed"
            && result.conclusion.as_deref() == Some("failure")
    }
    /// Optional exact-head log collection for failed result names chosen by `ci_log_candidate`.
    /// A provider may return unavailable outcomes; failure never grants a publication or CI-check
    /// capability.
    fn ci_job_logs(&self, _remote: &str, _head: &CommitSha, names: &[String]) -> Vec<CiJobLog> {
        names
            .iter()
            .map(|name| CiJobLog {
                name: name.clone(),
                job_id: None,
                run_id: None,
                run_attempt: None,
                outcome: CiLogOutcome::UnsupportedProvider,
                captured_at: Timestamp::now(),
                raw_bytes: 0,
                sanitized_bytes: 0,
                truncated: false,
                excerpt: None,
            })
            .collect()
    }
    fn create_approval_review(
        &self,
        _remote: &str,
        _number: u64,
        _head: &CommitSha,
        _body: &str,
    ) -> Result<MergeRequestReview> {
        Err(ForgeError::Other("approval reviews are unsupported".into()))
    }

    /// Explicit provider capability, separate from project/agent permissions. Deny by default.
    fn writes_allowed(&self) -> bool {
        false
    }
    fn writes_allowed_for(&self, _remote: &str) -> bool {
        self.writes_allowed()
    }
    /// Fetch credentials remain read-only on providers with scoped installation tokens.
    fn git_push_credentials(&self, remote: &str) -> Result<Option<HttpsCredentials>> {
        self.git_credentials(remote)
    }
    /// A separate credential for a human-authorized proposal that changes protected paths.
    /// Providers must opt in; ordinary publication credentials stay narrower.
    fn git_push_workflow_credentials(&self, _remote: &str) -> Result<Option<HttpsCredentials>> {
        Err(ForgeError::Other(
            "workflow-file publication credentials are unsupported".into(),
        ))
    }
    fn branch_head_optional(&self, remote: &str, branch: &str) -> Result<Option<CommitSha>> {
        match self.branch_head(remote, branch) {
            Ok(head) => Ok(Some(head)),
            Err(ForgeError::NotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }
    fn list_reviews(&self, _remote: &str, _number: u64) -> Result<Vec<MergeRequestReview>> {
        Err(ForgeError::Other("comment reviews are unsupported".into()))
    }
    /// All proposals on this source branch, including closed/merged ones, for retry reconciliation.
    fn proposals_for_branch(&self, _remote: &str, _branch: &str) -> Result<Vec<MergeRequestInfo>> {
        Err(ForgeError::Other(
            "proposal reconciliation is unsupported".into(),
        ))
    }
    /// Informational COMMENT only. Approval and change-request authority are separate features.
    fn create_comment_review(
        &self,
        _remote: &str,
        _number: u64,
        _head: &CommitSha,
        _body: &str,
    ) -> Result<MergeRequestReview> {
        Err(ForgeError::Other("comment reviews are unsupported".into()))
    }
    /// Server-advised backoff, persisted by the discovery controller across restarts.
    fn retry_after(&self) -> Option<Timestamp> {
        None
    }
    /// Server-advised backoff of improvement issue requests, kept apart from [`Self::retry_after`]
    /// so that issue work never holds up pull request work.
    fn issue_retry_after(&self) -> Option<Timestamp> {
        None
    }
    /// The client of improvement reporting, for adapters that keep a backoff: every request it
    /// sends, token renewals included, sets only [`Self::issue_retry_after`]'s backoff and waits
    /// for both. `None` for adapters without a backoff, whose own methods serve instead; use
    /// [`improvement_client`] to get either.
    /// Every request of the client ends by `deadline`.
    fn improvement_client(&self, _deadline: Deadline) -> Option<Box<dyn ImprovementClient + '_>> {
        None
    }
    /// URL the orchestrator's git cache fetches from and pushes to.
    fn clone_url(&self, remote: &str) -> String;
    /// Short-lived credentials for git over HTTPS, if the forge needs them.
    fn git_credentials(&self, remote: &str) -> Result<Option<HttpsCredentials>>;
    fn branch_head(&self, remote: &str, branch: &str) -> Result<CommitSha>;
    /// Ref fetched from the configured target remote, including PRs whose heads live in forks.
    fn merge_request_ref(&self, remote: &str, number: u64) -> Result<String>;
    fn create_merge_request(
        &self,
        remote: &str,
        request: &NewMergeRequest,
    ) -> Result<MergeRequestInfo>;
    fn update_merge_request(
        &self,
        remote: &str,
        number: u64,
        title: &str,
        body: &str,
    ) -> Result<()>;
    /// Comments on and closes exactly the expected open proposal the bot opened from an
    /// `artidezi/` branch, refusing before any write if it differs.
    fn close_merge_request(
        &self,
        _remote: &str,
        _expected: &ExpectedProposal<'_>,
        _comment: &str,
    ) -> Result<()> {
        Err(ForgeError::Other("closing proposals is unsupported".into()))
    }
    /// Comments on and closes exactly the expected open source pull request when its target
    /// branch, still at the expected commit, already contains its head, so that merging it would
    /// change nothing. Only for authors a merge handler names for `remote`; refuses before any
    /// write if the pull request or target differs or the head is not contained, with
    /// [`ForgeError::HeadMoved`] for a newer head of the same pull request.
    fn close_contained_merge_request(
        &self,
        _remote: &str,
        _expected: &ExpectedSource<'_>,
        _comment: &str,
    ) -> Result<()> {
        Err(ForgeError::Unsupported(
            "this forge adapter cannot close a source pull request whose head its target already contains; close it by hand".into(),
        ))
    }
    fn get_merge_request(&self, remote: &str, number: u64) -> Result<MergeRequestInfo>;
    /// Complete open listing for discovery. Providers may avoid fetching details and checks here;
    /// the caller must fetch a full merge request before preparing new work.
    fn list_open_merge_request_summaries(
        &self,
        remote: &str,
        author: Option<&str>,
    ) -> Result<Vec<MergeRequestListing>> {
        self.list_open_merge_requests(remote, author).map(|pulls| {
            pulls
                .into_iter()
                .map(|details| MergeRequestListing {
                    summary: MergeRequestSummary::from(&details),
                    details: Some(details),
                })
                .collect()
        })
    }
    /// Open merge requests, optionally filtered by author login.
    fn list_open_merge_requests(
        &self,
        remote: &str,
        author: Option<&str>,
    ) -> Result<Vec<MergeRequestInfo>>;
    /// Merges only if the merge request's head still equals `expected_head`. Returns the resulting
    /// commit on the target branch.
    fn merge(
        &self,
        remote: &str,
        number: u64,
        expected_head: &CommitSha,
        method: MergeMethod,
    ) -> Result<CommitSha>;
    /// Creates a new tag. Never moves or deletes an existing one.
    /// The commit an existing tag points at. Providers that can't create tags have none.
    fn tag_commit(&self, _remote: &str, _name: &str) -> Result<Option<CommitSha>> {
        Ok(None)
    }
    fn create_tag(&self, remote: &str, name: &str, commit: &CommitSha) -> Result<()>;

    /// What attention observation can read through this adapter.
    fn observation_support(&self) -> ObservationSupport {
        ObservationSupport::default()
    }
    /// Issues and pull requests updated at or after `since`, in every state; with no `since`,
    /// every open one. The listing must be complete, or the call fails.
    fn list_threads(
        &self,
        _remote: &str,
        _since: Option<Timestamp>,
    ) -> Result<Vec<ObservedThread>> {
        Err(ForgeError::Unsupported(
            "this forge adapter does not observe issues".into(),
        ))
    }
    /// Conversation comments of the repository updated at or after `since`, complete.
    fn list_comments_since(
        &self,
        _remote: &str,
        _since: Timestamp,
    ) -> Result<Vec<ObservedComment>> {
        Err(ForgeError::Unsupported(
            "this forge adapter does not observe comments".into(),
        ))
    }
    /// Every conversation comment of one issue or pull request.
    fn list_thread_comments(&self, _remote: &str, _number: u64) -> Result<Vec<ObservedComment>> {
        Err(ForgeError::Unsupported(
            "this forge adapter does not observe comments".into(),
        ))
    }
    /// The branch a pull request targets, read with the observation credentials from the pull
    /// request alone: unlike `get_merge_request`, no checks or other details.
    fn pull_request_target(&self, _remote: &str, _number: u64) -> Result<String> {
        Err(ForgeError::Unsupported(
            "this forge adapter does not observe pull requests".into(),
        ))
    }

    /// Whether current configuration grants issue writes to `remote`. Every issue write checks
    /// it again itself; this lets callers refuse before planning one.
    fn issue_writes_allowed_for(&self, _remote: &str) -> bool {
        false
    }
    /// Every open issue carrying `label`, without pull requests. The listing must be complete, or
    /// the call fails; one too large for a single read is `TooLarge`.
    fn list_open_issues_with_label(&self, _remote: &str, _label: &str) -> Result<Vec<Issue>> {
        Err(ForgeError::Unsupported(
            "this forge adapter does not read issues".into(),
        ))
    }
    /// Every closed issue carrying `label` that closed at or after `since`, without pull
    /// requests. Closing an issue updates it, so forges list those updated since then and keep
    /// the ones that closed since. The listing must be complete, or the call fails; one too large
    /// for a single read is `TooLarge`.
    fn list_closed_issues_with_label(
        &self,
        _remote: &str,
        _label: &str,
        _since: Timestamp,
    ) -> Result<Vec<Issue>> {
        Err(ForgeError::Unsupported(
            "this forge adapter does not read issues".into(),
        ))
    }
    /// One issue, in any state. A pull request with this number is an error.
    fn get_issue(&self, _remote: &str, _number: u64) -> Result<IssueLookup> {
        Err(ForgeError::Unsupported(
            "this forge adapter does not read issues".into(),
        ))
    }
    /// For recovery after a lost response: issues opened by ArtiDezi, in any state, updated at or
    /// after `since`, whose body contains `marker`. An issue created at or after `since` is
    /// always among them. The listing must be complete, or the call fails.
    fn find_own_issues_with_marker(
        &self,
        _remote: &str,
        _marker: &str,
        _since: Timestamp,
    ) -> Result<Vec<Issue>> {
        Err(ForgeError::Unsupported(
            "this forge adapter does not read issues".into(),
        ))
    }
    /// Conversation comments of one issue updated at or after `since` (all with `None`), with
    /// their bodies, oldest first. The listing must be complete, or the call fails.
    fn list_issue_comments(
        &self,
        _remote: &str,
        _number: u64,
        _since: Option<Timestamp>,
    ) -> Result<Vec<IssueComment>> {
        Err(ForgeError::Unsupported(
            "this forge adapter does not read issues".into(),
        ))
    }
    /// The latest `limit` conversation comments of one issue, oldest first, with its total
    /// count. Forges that page comment listings read only the pages holding them; the default
    /// lists every comment and keeps the latest.
    fn latest_issue_comments(
        &self,
        remote: &str,
        number: u64,
        limit: usize,
    ) -> Result<LatestIssueComments> {
        Ok(LatestIssueComments::of(
            self.list_issue_comments(remote, number, None)?,
            limit,
        ))
    }
    /// Opens an issue with its label, creating the label first where the forge needs that.
    /// Refused unless `issue_writes_allowed_for(remote)`. Never retried: a lost response may
    /// still have opened the issue.
    fn create_issue(&self, _remote: &str, _issue: &NewIssue) -> Result<Issue> {
        Err(ForgeError::Unsupported(
            "this forge adapter does not write issues".into(),
        ))
    }
    /// Comments on an issue ArtiDezi opened, in any state. Refused unless
    /// `issue_writes_allowed_for(remote)`.
    fn comment_on_issue(&self, _remote: &str, _number: u64, _body: &str) -> Result<IssueComment> {
        Err(ForgeError::Unsupported(
            "this forge adapter does not write issues".into(),
        ))
    }
    /// Closes an issue ArtiDezi opened and returns it as closed. An already closed issue is
    /// returned without a write. Refused unless `issue_writes_allowed_for(remote)`.
    fn close_issue(&self, _remote: &str, _number: u64) -> Result<Issue> {
        Err(ForgeError::Unsupported(
            "this forge adapter does not write issues".into(),
        ))
    }
}

/// What improvement reporting asks of a forge: issue reads and writes, and the read-only pull
/// request checks of delivery recovery. Each method behaves like the [`ForgeAdapter`] method of the
/// same name, except that pull requests may come without their checks (pending, no results).
pub trait ImprovementClient {
    fn get_merge_request(&self, remote: &str, number: u64) -> Result<MergeRequestInfo>;
    fn list_reviews(&self, remote: &str, number: u64) -> Result<Vec<MergeRequestReview>>;
    fn proposals_for_branch(&self, remote: &str, branch: &str) -> Result<Vec<MergeRequestInfo>>;
    fn list_open_issues_with_label(&self, remote: &str, label: &str) -> Result<Vec<Issue>>;
    fn list_closed_issues_with_label(
        &self,
        remote: &str,
        label: &str,
        since: Timestamp,
    ) -> Result<Vec<Issue>>;
    fn get_issue(&self, remote: &str, number: u64) -> Result<IssueLookup>;
    fn find_own_issues_with_marker(
        &self,
        remote: &str,
        marker: &str,
        since: Timestamp,
    ) -> Result<Vec<Issue>>;
    fn list_issue_comments(
        &self,
        remote: &str,
        number: u64,
        since: Option<Timestamp>,
    ) -> Result<Vec<IssueComment>>;
    fn latest_issue_comments(
        &self,
        remote: &str,
        number: u64,
        limit: usize,
    ) -> Result<LatestIssueComments>;
    fn create_issue(&self, remote: &str, issue: &NewIssue) -> Result<Issue>;
    fn comment_on_issue(&self, remote: &str, number: u64, body: &str) -> Result<IssueComment>;
    fn close_issue(&self, remote: &str, number: u64) -> Result<Issue>;
}

/// The client of improvement reporting for `adapter`, whose requests end by `deadline`: its own
/// lane where it has one, otherwise the adapter's ordinary methods. Those check the deadline only
/// before each call.
pub fn improvement_client(
    adapter: &dyn ForgeAdapter,
    deadline: Deadline,
) -> Box<dyn ImprovementClient + '_> {
    adapter
        .improvement_client(deadline.clone())
        .unwrap_or_else(|| Box::new(SameLane(adapter, deadline)))
}

/// An adapter without a backoff of its own serves improvement reporting with its usual methods,
/// checking the deadline before each.
pub(crate) struct SameLane<A>(pub(crate) A, pub(crate) Deadline);

impl<A, D> ImprovementClient for SameLane<A>
where
    A: std::ops::Deref<Target = D>,
    D: ForgeAdapter + ?Sized,
{
    fn get_merge_request(&self, remote: &str, number: u64) -> Result<MergeRequestInfo> {
        self.1.check()?;
        self.1.bound(self.0.get_merge_request(remote, number))
    }
    fn list_reviews(&self, remote: &str, number: u64) -> Result<Vec<MergeRequestReview>> {
        self.1.check()?;
        self.1.bound(self.0.list_reviews(remote, number))
    }
    fn proposals_for_branch(&self, remote: &str, branch: &str) -> Result<Vec<MergeRequestInfo>> {
        self.1.check()?;
        self.1.bound(self.0.proposals_for_branch(remote, branch))
    }
    fn list_open_issues_with_label(&self, remote: &str, label: &str) -> Result<Vec<Issue>> {
        self.1.check()?;
        self.1
            .bound(self.0.list_open_issues_with_label(remote, label))
    }
    fn list_closed_issues_with_label(
        &self,
        remote: &str,
        label: &str,
        since: Timestamp,
    ) -> Result<Vec<Issue>> {
        self.1.check()?;
        self.1
            .bound(self.0.list_closed_issues_with_label(remote, label, since))
    }
    fn get_issue(&self, remote: &str, number: u64) -> Result<IssueLookup> {
        self.1.check()?;
        self.1.bound(self.0.get_issue(remote, number))
    }
    fn find_own_issues_with_marker(
        &self,
        remote: &str,
        marker: &str,
        since: Timestamp,
    ) -> Result<Vec<Issue>> {
        self.1.check()?;
        self.1
            .bound(self.0.find_own_issues_with_marker(remote, marker, since))
    }
    fn list_issue_comments(
        &self,
        remote: &str,
        number: u64,
        since: Option<Timestamp>,
    ) -> Result<Vec<IssueComment>> {
        self.1.check()?;
        self.1
            .bound(self.0.list_issue_comments(remote, number, since))
    }
    fn latest_issue_comments(
        &self,
        remote: &str,
        number: u64,
        limit: usize,
    ) -> Result<LatestIssueComments> {
        self.1.check()?;
        self.1
            .bound(self.0.latest_issue_comments(remote, number, limit))
    }
    fn create_issue(&self, remote: &str, issue: &NewIssue) -> Result<Issue> {
        self.1.check()?;
        self.1.bound(self.0.create_issue(remote, issue))
    }
    fn comment_on_issue(&self, remote: &str, number: u64, body: &str) -> Result<IssueComment> {
        self.1.check()?;
        self.1.bound(self.0.comment_on_issue(remote, number, body))
    }
    fn close_issue(&self, remote: &str, number: u64) -> Result<Issue> {
        self.1.check()?;
        self.1.bound(self.0.close_issue(remote, number))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_merge_authors_are_scoped_per_repository() {
        let mut authors: SourceMergeAuthors = [("Acme/App".to_owned(), "Renovate-Bot".to_owned())]
            .into_iter()
            .collect();
        authors.allow(
            "acme/lib",
            MergeAuthor::Pattern(regex::Regex::new("^(?i:deps-[a-z]+)$").unwrap()),
        );
        authors.allow("acme/site", MergeAuthor::Any);
        assert!(authors.permits("acme/app", "renovate-bot"));
        assert!(!authors.permits("acme/app", "renovate-bot2"));
        assert!(!authors.permits("acme/lib", "renovate-bot"));
        assert!(authors.permits("ACME/lib", "Deps-Bot"));
        assert!(!authors.permits("acme/lib", "deps-bot-2"));
        assert!(authors.permits("acme/site", "anyone"));
        assert!(!authors.permits("acme/other", "anyone"));
        assert!(authors.covers("acme/APP") && !authors.covers("acme/other"));
    }
}
