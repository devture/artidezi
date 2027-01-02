// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Forgejo adapter over the Gitea-compatible REST API (`/api/v1`), authenticated with a personal
//! access token of the bot user. Also works against Gitea, which is not a goal but falls out of
//! the shared API.

use std::collections::BTreeSet;

use artidezi_contract::common::CommitSha;
use artidezi_git::cache::HttpsCredentials;
use serde::Deserialize;
use serde_json::json;

use crate::*;

mod ci_logs;

#[derive(Clone)]
pub struct ForgejoForge {
    /// Instance root, for example `https://code.example.org`. No trailing slash.
    base_url: String,
    token: String,
    bot_login: String,
    agent: ureq::Agent,
    /// Lowercased `owner/name` remotes whose source pull requests this adapter may approve.
    approval_repositories: BTreeSet<String>,
    /// Lowercased `(remote, author)` pairs whose pull requests this adapter may merge.
    merge_authors: SourceMergeAuthors,
    /// Narrower still: authors whose pull requests may be approved or merged with no checks.
    without_checks: SourceActionsWithoutChecks,
    /// Repositories where this adapter may open, comment on and close improvement issues.
    issue_writes: IssueWriteRepositories,
    /// Bounds the requests of improvement reporting's copy of the adapter.
    deadline: crate::Deadline,
}

/// The timeout of one request, unless a caller's deadline is nearer.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Pages of commit statuses read before refusing an incomplete listing.
const MAX_STATUS_PAGES: u32 = 10;
/// Attempts while Forgejo is still recalculating mergeability after a review or status change.
const MERGE_ATTEMPTS: u32 = 20;

#[derive(Deserialize)]
struct BranchResponse {
    commit: BranchCommit,
}

#[derive(Deserialize)]
struct BranchCommit {
    id: String,
}

#[derive(Deserialize)]
struct PullResponse {
    number: u64,
    html_url: String,
    title: String,
    #[serde(default)]
    body: Option<String>,
    user: UserRef,
    head: RefInfo,
    base: RefInfo,
    state: String,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    merge_commit_sha: Option<String>,
    #[serde(default)]
    draft: bool,
}

impl PullResponse {
    fn source_branch(&self) -> &str {
        // After merge and branch deletion, Forgejo uses the PR ref as head.ref
        // and keeps the original branch in head.label.
        if self.merged
            && self.state != "open"
            && self.head.name == format!("refs/pull/{}/head", self.number)
            && let Some(label) = self.head.label.as_deref()
            && !label.starts_with("refs/")
            && git2::Reference::is_valid_name(&format!("refs/heads/{label}"))
        {
            return label;
        }
        &self.head.name
    }
}

#[derive(Deserialize)]
struct UserRef {
    login: String,
    #[serde(default)]
    id: i64,
    /// Gitea's user type (`User`, `Organization` or `Bot`); Forgejo has none.
    #[serde(default, rename = "type")]
    kind: Option<String>,
}

impl UserRef {
    /// Forgejo has no bot mark of its own. System accounts (the Ghost of a deleted user, the
    /// Actions user) have negative IDs on Forgejo and Gitea, and Gitea marks bot users by type.
    fn actor(self) -> Actor {
        let bot = self.id < 0
            || self.kind.as_deref() == Some("Bot")
            || crate::bot_login_suffix(&self.login);
        Actor {
            login: self.login,
            bot,
        }
    }
}

#[derive(Deserialize)]
struct IssueResponse {
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: Option<String>,
    user: UserRef,
    state: String,
    created_at: Timestamp,
    updated_at: Timestamp,
    #[serde(default)]
    closed_at: Option<Timestamp>,
    #[serde(default)]
    comments: u64,
    #[serde(default)]
    pull_request: Option<IssuePullMeta>,
}

#[derive(Deserialize)]
struct IssuePullMeta {
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    draft: bool,
}

#[derive(Deserialize)]
struct CommentResponse {
    id: u64,
    user: UserRef,
    created_at: Timestamp,
    updated_at: Timestamp,
    #[serde(default)]
    issue_url: String,
    #[serde(default)]
    pull_request_url: String,
}

impl CommentResponse {
    fn into_comment(self, number: Option<u64>) -> Result<ObservedComment> {
        let number = number
            .or_else(|| crate::number_from_url(&self.issue_url))
            .or_else(|| crate::number_from_url(&self.pull_request_url))
            .ok_or_else(|| ForgeError::Other("Forgejo comment without its issue".into()))?;
        Ok(ObservedComment {
            id: self.id,
            number,
            author: self.user.actor(),
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

/// An issue as the issue endpoints report it, labels included.
#[derive(Deserialize)]
struct IssueRecord {
    number: u64,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: Option<String>,
    user: UserRef,
    state: String,
    #[serde(default)]
    labels: Option<Vec<LabelRecord>>,
    created_at: Timestamp,
    updated_at: Timestamp,
    #[serde(default)]
    closed_at: Option<Timestamp>,
    #[serde(default)]
    pull_request: Option<serde_json::Value>,
}

impl IssueRecord {
    /// The issue, refusing a pull request that the issue endpoints also report.
    fn into_issue(self) -> Result<Issue> {
        if self.pull_request.is_some() {
            return Err(ForgeError::Other(format!(
                "#{} is a pull request, not an issue",
                self.number
            )));
        }
        let state = match self.state.as_str() {
            "open" => IssueState::Open,
            "closed" => IssueState::Closed {
                at: self.closed_at.unwrap_or(self.updated_at),
            },
            other => {
                return Err(ForgeError::Other(format!(
                    "Forgejo issue #{} has an unknown state {other:?}",
                    self.number
                )));
            }
        };
        Ok(Issue {
            number: self.number,
            url: self.html_url,
            title: self.title,
            body: self.body.unwrap_or_default(),
            author: self.user.actor(),
            labels: self
                .labels
                .unwrap_or_default()
                .into_iter()
                .map(|label| label.name)
                .collect(),
            state,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

#[derive(Deserialize)]
struct LabelRecord {
    #[serde(default)]
    id: u64,
    name: String,
}

#[derive(Deserialize)]
struct IssueCommentRecord {
    id: u64,
    #[serde(default)]
    html_url: String,
    user: UserRef,
    #[serde(default)]
    body: String,
    created_at: Timestamp,
}

impl IssueCommentRecord {
    fn into_comment(self, number: u64) -> IssueComment {
        IssueComment {
            id: self.id,
            number,
            url: self.html_url,
            author: self.user.actor(),
            body: self.body,
            created_at: self.created_at,
        }
    }
}

/// Color of the improvement label when ArtiDezi creates it.
const LABEL_COLOR: &str = "#1d76db";

/// Pages of a listing read before refusing it as too large for one observation pass.
/// How often a paged listing is read again after an earlier page changed during the read.
const STABLE_LISTING_READS: usize = 3;
const MAX_OBSERVATION_PAGES: u32 = 40;

fn too_large(path: &str) -> ForgeError {
    ForgeError::TooLarge(format!(
        "{path}: more than {} entries; too large to observe",
        MAX_OBSERVATION_PAGES * 50
    ))
}

#[derive(Deserialize)]
struct RefInfo {
    #[serde(rename = "ref")]
    name: String,
    #[serde(default)]
    label: Option<String>,
    sha: String,
}

#[derive(Deserialize)]
struct CombinedStatus {
    #[serde(default)]
    sha: String,
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    statuses: Option<Vec<StatusEntry>>,
}

#[derive(Deserialize)]
struct StatusEntry {
    #[serde(default)]
    context: String,
    #[serde(alias = "state")]
    status: String,
    #[serde(default)]
    target_url: String,
}

/// The overall state of the latest status per context. Forgejo's own combined state only covers
/// the first page, so it is derived here from the complete listing. Unknown states keep waiting.
fn summarize_statuses(statuses: &[StatusEntry]) -> ChecksState {
    let has = |states: &[&str]| statuses.iter().any(|s| states.contains(&s.status.as_str()));
    if statuses.is_empty() {
        ChecksState::Absent
    } else if !statuses.iter().all(|s| {
        matches!(
            s.status.as_str(),
            "success" | "failure" | "error" | "warning" | "skipped"
        )
    }) {
        ChecksState::Pending
    } else if has(&["failure", "error", "warning"]) {
        ChecksState::Failure
    } else if has(&["success"]) {
        ChecksState::Success
    } else {
        ChecksState::Inconclusive
    }
}

impl ForgejoForge {
    /// Closes an open pull request whose head was just checked to be `head` and, with `target`,
    /// whose target branch was just checked to be at that commit. A push, retargeting or target
    /// move that lands in between is reopened for human review.
    fn close_pull(
        &self,
        remote: &str,
        number: u64,
        head: &CommitSha,
        target: Option<(&str, &CommitSha)>,
    ) -> Result<()> {
        let (owner, repo) = Self::split(remote)?;
        let pull: PullResponse = serde_json::from_str(&self.send_json(
            "PATCH",
            &format!("/repos/{owner}/{repo}/pulls/{number}"),
            &json!({"state": "closed"}),
        )?)
        .map_err(|e| ForgeError::Other(e.to_string()))?;
        let moved = || {
            pull.head.sha != head.as_str()
                || target.is_some_and(|(branch, commit)| {
                    pull.base.name != branch
                        || self
                            .branch_head(remote, branch)
                            .map_or(true, |current| &current != commit)
                })
        };
        if pull.number == number && !pull.merged && moved() {
            let reopened = self
                .send_json(
                    "PATCH",
                    &format!("/repos/{owner}/{repo}/pulls/{number}"),
                    &json!({"state": "open"}),
                )
                .is_ok()
                && self
                    .get_merge_request(remote, number)
                    .is_ok_and(|pull| pull.state == MergeRequestState::Open);
            return Err(ForgeError::Other(if reopened {
                "pull request moved while it was being closed; reopened it for human review".into()
            } else {
                "pull request moved while it was being closed and could not be reopened; reopen it by hand".into()
            }));
        }
        if pull.number != number || pull.state != "closed" || pull.merged {
            return Err(ForgeError::Other(
                "forge did not confirm closing the expected pull request".into(),
            ));
        }
        Ok(())
    }

    /// Whether commit `target` contains `head`. Forgejo and Gitea list no commits for histories
    /// without a merge base, so `head` must add nothing to `target` while `target` adds commits to
    /// `head`.
    fn commit_contains(&self, remote: &str, target: &CommitSha, head: &CommitSha) -> Result<bool> {
        #[derive(Deserialize)]
        struct Comparison {
            total_commits: u64,
        }
        let (owner, repo) = Self::split(remote)?;
        if target == head {
            return Ok(true);
        }
        let added = |base: &CommitSha, tip: &CommitSha| {
            self.get_json::<Comparison>(&format!(
                "/repos/{owner}/{repo}/compare/{}...{}",
                base.as_str(),
                tip.as_str()
            ))
            .map(|c| c.total_commits)
        };
        Ok(added(target, head)? == 0 && added(head, target)? > 0)
    }

    pub fn new(base_url: &str, token: &str, bot_login: &str) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            )
            .build()
            .into();
        Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            token: token.to_owned(),
            bot_login: bot_login.to_owned(),
            agent,
            approval_repositories: BTreeSet::new(),
            merge_authors: SourceMergeAuthors::default(),
            without_checks: SourceActionsWithoutChecks::default(),
            issue_writes: IssueWriteRepositories::default(),
            deadline: crate::Deadline::NONE,
        }
    }

    /// `request`, timed out by the deadline when that is nearer; an error once it passed.
    fn timed<B>(&self, request: ureq::RequestBuilder<B>) -> Result<ureq::RequestBuilder<B>> {
        let timeout = self.deadline.timeout(REQUEST_TIMEOUT)?;
        Ok(request.config().timeout_global(Some(timeout)).build())
    }

    /// A failed request, as a missed deadline when the deadline cut it short.
    fn lost(&self, error: ureq::Error) -> ForgeError {
        self.deadline
            .bound::<()>(Err(transport_error(error)))
            .unwrap_err()
    }

    /// Issue writes, derived from configuration like the source action sets. Without it the
    /// adapter opens, comments on and closes no issue, and creates no label.
    pub fn with_issue_writes(mut self, repositories: IssueWriteRepositories) -> Self {
        self.issue_writes = repositories;
        self
    }

    /// Source approval and merge authority, narrower than ordinary publication. Merges of other
    /// authors' pull requests are limited to the authors merge handlers name per repository.
    /// Without it the adapter approves nothing and merges only ArtiDezi's own proposals.
    pub fn with_source_actions(
        mut self,
        approvals: impl IntoIterator<Item = String>,
        merges: SourceMergeAuthors,
    ) -> Self {
        self.approval_repositories = approvals
            .into_iter()
            .map(|remote| remote.to_ascii_lowercase())
            .collect();
        self.merge_authors = merges;
        self
    }

    /// Source approvals and merges that may proceed when the forge reports no checks at all for
    /// the head. Each still needs the matching `with_source_actions` authority.
    pub fn with_source_actions_without_checks(
        mut self,
        actions: SourceActionsWithoutChecks,
    ) -> Self {
        self.without_checks = actions;
        self
    }

    fn api(&self, path: &str) -> String {
        format!("{}/api/v1{path}", self.base_url)
    }

    fn auth(&self) -> String {
        format!("token {}", self.token)
    }

    fn check(&self, status: u16, body: &str, what: &str) -> Result<()> {
        match status {
            200..=299 => Ok(()),
            404 => Err(ForgeError::NotFound {
                entity: "resource",
                id: what.to_owned(),
            }),
            _ => {
                let message = format!("{what}: HTTP {status}: {}", body.trim());
                Err(if crate::temporary_status(status) {
                    ForgeError::Temporary(message)
                } else {
                    ForgeError::Other(message)
                })
            }
        }
    }

    fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let mut response = self
            .timed(self.agent.get(self.api(path)))?
            .header("Authorization", &self.auth())
            .call()
            .map_err(|e| self.lost(e))?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(|e| self.lost(e))?;
        self.check(status, &body, path)?;
        serde_json::from_str(&body).map_err(|e| ForgeError::Other(format!("{path}: bad JSON: {e}")))
    }

    /// One page of a listing (50 entries) and the size it reports in `X-Total-Count`.
    fn get_page<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        page: u32,
    ) -> Result<(Vec<T>, Option<usize>)> {
        let separator = if path.contains('?') { '&' } else { '?' };
        let url = format!("{path}{separator}limit=50&page={page}");
        let mut response = self
            .timed(self.agent.get(self.api(&url)))?
            .header("Authorization", &self.auth())
            .call()
            .map_err(|e| self.lost(e))?;
        let status = response.status().as_u16();
        let total = response
            .headers()
            .get("x-total-count")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok());
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(|e| self.lost(e))?;
        self.check(status, &body, path)?;
        let batch: Vec<T> = serde_json::from_str(&body)
            .map_err(|e| ForgeError::Other(format!("{path}: bad JSON: {e}")))?;
        Ok((batch, total))
    }

    /// Reads every page of a listing that reports its size in `X-Total-Count`. A size that changes
    /// between pages means the listing moved under the reader, so it is refused as incomplete.
    /// Forgejo and Gitea answer list endpoints without validators, so nothing is conditional.
    fn get_all<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<Vec<T>> {
        let mut items = Vec::new();
        let mut expected: Option<usize> = None;
        for page in 1..=MAX_OBSERVATION_PAGES {
            let (batch, total) = self.get_page::<T>(path, page)?;
            if expected.is_some_and(|count| Some(count) != total) {
                return Err(ForgeError::Temporary(format!(
                    "{path}: the listing changed while reading it; retry"
                )));
            }
            // A listing reported larger than one read accepts is refused at its first page.
            if total.is_some_and(|total| total > MAX_OBSERVATION_PAGES as usize * 50) {
                return Err(too_large(path));
            }
            expected = total;
            let short = batch.is_empty();
            items.extend(batch);
            match total {
                Some(total) if items.len() >= total => return Ok(items),
                // Without a count, a short page ends the listing.
                None if short || items.len() % 50 != 0 => return Ok(items),
                _ if short => {
                    return Err(ForgeError::Temporary(format!(
                        "{path}: the listing ended before its reported size; retry"
                    )));
                }
                _ => {}
            }
        }
        Err(too_large(path))
    }

    /// Like `get_all`, but also notices movements that keep the reported size, such as one entry
    /// leaving an earlier page while another joins a later one, even when they are undone before
    /// the read ends: pages are fetched by offset, so that would hide an entry. A listing longer
    /// than one page requests every page again after the last one, the last included, and starts
    /// over when one of them changed, at most `STABLE_LISTING_READS` times, then fails as
    /// temporary. Pages are compared by `version`, which must change with any change to an entry
    /// (an issue's number and `updated_at`, which a close and a reopen both move), not only by
    /// the entries they list. A single page costs nothing extra.
    fn get_all_stable<T: serde::de::DeserializeOwned, V: PartialEq>(
        &self,
        path: &str,
        version: impl Fn(&T) -> V,
    ) -> Result<Vec<T>> {
        let versions = |entries: &[T]| entries.iter().map(&version).collect::<Vec<V>>();
        'read: for _ in 0..STABLE_LISTING_READS {
            let items: Vec<T> = self.get_all(path)?;
            let pages = items.len().div_ceil(50);
            if pages > 1 {
                for page in 1..=pages {
                    let (again, _) = self.get_page::<T>(path, page as u32)?;
                    let read = &items[(page - 1) * 50..(page * 50).min(items.len())];
                    if versions(&again) != versions(read) {
                        continue 'read;
                    }
                }
            }
            return Ok(items);
        }
        Err(ForgeError::Temporary(format!(
            "{path}: the listing kept changing while it was read; retry"
        )))
    }

    /// Streams a plaintext job log into `consume`, bounded like every collected CI log.
    fn job_log(
        &self,
        path: &str,
        consume: impl FnMut(&[u8]),
    ) -> std::result::Result<u64, CiLogOutcome> {
        let mut response = self
            .agent
            .get(self.api(path))
            .header("Authorization", &self.auth())
            .header("Accept-Encoding", "identity")
            .call()
            .map_err(|_| CiLogOutcome::FetchFailed)?;
        match response.status().as_u16() {
            200 => crate::ci_log::read_bounded(&mut response, consume),
            401 | 403 => Err(CiLogOutcome::PermissionDenied),
            404 | 410 => Err(CiLogOutcome::MissingOrInaccessible),
            _ => Err(CiLogOutcome::FetchFailed),
        }
    }

    fn send_json(&self, method: &str, path: &str, payload: &serde_json::Value) -> Result<String> {
        let request = match method {
            "POST" => self.agent.post(self.api(path)),
            "PATCH" => self.agent.patch(self.api(path)),
            _ => unreachable!("unsupported method"),
        };
        let mut response = self
            .timed(request)?
            .header("Authorization", &self.auth())
            .send_json(payload)
            .map_err(|e| self.lost(e))?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(|e| self.lost(e))?;
        self.check(status, &body, path)?;
        Ok(body)
    }

    fn split(remote: &str) -> Result<(&str, &str)> {
        remote
            .split_once('/')
            .filter(|(o, r)| !o.is_empty() && !r.is_empty() && !r.contains('/'))
            .ok_or_else(|| ForgeError::Other(format!("remote {remote:?} is not owner/name")))
    }

    /// The latest status of every context reported for `sha`, across all pages.
    fn statuses_for(&self, owner: &str, repo: &str, sha: &str) -> Result<Vec<StatusEntry>> {
        let mut statuses: Vec<StatusEntry> = Vec::new();
        let mut expected = None;
        for page in 1..=MAX_STATUS_PAGES {
            let combined: CombinedStatus = self.get_json(&format!(
                "/repos/{owner}/{repo}/commits/{sha}/status?limit=50&page={page}"
            ))?;
            let batch = combined.statuses.unwrap_or_default();
            if (!batch.is_empty() && !combined.sha.eq_ignore_ascii_case(sha))
                || expected.is_some_and(|count| count != combined.total_count)
            {
                return Err(ForgeError::Temporary(
                    "Forgejo commit statuses changed while reading them; retry".into(),
                ));
            }
            expected = Some(combined.total_count);
            let empty = batch.is_empty();
            statuses.extend(batch);
            if statuses.len() == combined.total_count {
                break;
            }
            if empty || statuses.len() > combined.total_count || page == MAX_STATUS_PAGES {
                return Err(ForgeError::Other(
                    "Forgejo commit-status listing is incomplete".into(),
                ));
            }
        }
        let contexts: BTreeSet<_> = statuses.iter().map(|s| s.context.as_str()).collect();
        if contexts.len() != statuses.len() {
            return Err(ForgeError::Temporary(
                "Forgejo commit statuses changed while reading them; retry".into(),
            ));
        }
        Ok(statuses)
    }

    fn info(&self, owner: &str, repo: &str, pull: PullResponse) -> Result<MergeRequestInfo> {
        let source_branch = pull.source_branch().to_owned();
        let state = if pull.merged {
            MergeRequestState::Merged
        } else if pull.state == "open" {
            MergeRequestState::Open
        } else {
            MergeRequestState::Closed
        };
        // Forgejo Actions and external CI both report commit statuses; there are no check runs.
        let (checks, check_results) = if state == MergeRequestState::Open {
            let statuses = self.statuses_for(owner, repo, &pull.head.sha)?;
            let checks = summarize_statuses(&statuses);
            let results = statuses
                .into_iter()
                .map(|status| CheckResult {
                    kind: CheckResultKind::CommitStatus,
                    name: status.context,
                    status: status.status,
                    conclusion: None,
                })
                .collect();
            (checks, results)
        } else {
            (ChecksState::Pending, Vec::new())
        };
        Ok(MergeRequestInfo {
            number: pull.number,
            url: pull.html_url,
            title: pull.title,
            body: pull.body.unwrap_or_default(),
            author_login: pull.user.login,
            source_branch,
            target_branch: pull.base.name,
            head_commit: CommitSha(pull.head.sha),
            merge_commit: pull.merge_commit_sha.map(CommitSha),
            state,
            draft: pull.draft,
            checks,
            check_results: Some(check_results),
        })
    }

    /// A GET whose status the caller interprets.
    fn get_status(&self, path: &str) -> Result<(u16, String)> {
        let mut response = self
            .timed(self.agent.get(self.api(path)))?
            .header("Authorization", &self.auth())
            .call()
            .map_err(|e| self.lost(e))?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(|e| self.lost(e))?;
        Ok((status, body))
    }

    /// The ID of the repository's label named `label`, preferring an exact match over one that
    /// differs only in case.
    fn label_id(&self, owner: &str, repo: &str, label: &str) -> Result<Option<u64>> {
        let labels: Vec<LabelRecord> = self.get_all(&format!("/repos/{owner}/{repo}/labels"))?;
        Ok(labels
            .iter()
            .find(|l| l.name == label)
            .or_else(|| {
                labels
                    .iter()
                    .find(|l| l.name.to_lowercase() == label.to_lowercase())
            })
            .map(|l| l.id)
            .filter(|id| *id != 0))
    }

    /// The label's ID, creating the label if the repository has none of that name. Forgejo and
    /// Gitea attach labels to new issues by ID only.
    fn ensure_label(&self, owner: &str, repo: &str, label: &str) -> Result<u64> {
        if let Some(id) = self.label_id(owner, repo, label)? {
            return Ok(id);
        }
        let created = self.send_json(
            "POST",
            &format!("/repos/{owner}/{repo}/labels"),
            &json!({"name": label, "color": LABEL_COLOR,
                "description": "Debt found by ArtiDezi during an assessment"}),
        );
        match created {
            Ok(body) => {
                let created: LabelRecord = serde_json::from_str(&body)
                    .map_err(|e| ForgeError::Other(format!("label: bad JSON: {e}")))?;
                if created.id == 0 || created.name != label {
                    return Err(ForgeError::Other(
                        "Forgejo did not confirm creating the label".into(),
                    ));
                }
                Ok(created.id)
            }
            // Someone else may have created it in the meantime.
            Err(error) => self.label_id(owner, repo, label)?.ok_or(error),
        }
    }

    /// ArtiDezi's own issue, for a write to it.
    fn own_issue(&self, remote: &str, number: u64) -> Result<Issue> {
        match self.get_issue(remote, number)? {
            IssueLookup::Found(issue) => {
                crate::require_own_issue(&issue, &self.bot_login)?;
                Ok(issue)
            }
            IssueLookup::Gone => Err(ForgeError::NotFound {
                entity: "issue",
                id: number.to_string(),
            }),
            IssueLookup::Inaccessible(reason) => Err(ForgeError::Other(format!(
                "issue #{number} is inaccessible: {reason}"
            ))),
        }
    }

    /// Creates a private, initialized repository for the token's user. Test tooling only.
    pub fn create_repository(&self, name: &str, default_branch: &str) -> Result<String> {
        self.send_json(
            "POST",
            "/user/repos",
            &json!({"name": name, "private": true, "auto_init": true, "default_branch": default_branch}),
        )?;
        Ok(format!("{}/{name}", self.bot_login))
    }

    /// Grants another user write access to a repository. Test tooling only.
    pub fn add_collaborator(&self, remote: &str, login: &str) -> Result<()> {
        let (owner, repo) = Self::split(remote)?;
        let path = format!("/repos/{owner}/{repo}/collaborators/{login}");
        let mut response = self
            .agent
            .put(self.api(&path))
            .header("Authorization", &self.auth())
            .send_json(json!({"permission": "write"}))
            .map_err(transport_error)?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(transport_error)?;
        self.check(status, &body, &path)
    }

    /// Submits a review with any event as this adapter's user. Test tooling only: ArtiDezi itself
    /// only comments and approves.
    pub fn submit_review_for_test(
        &self,
        remote: &str,
        number: u64,
        head: &CommitSha,
        event: &str,
        body: &str,
    ) -> Result<()> {
        self.send_json(
            "POST",
            &format!("/repos/{remote}/pulls/{number}/reviews"),
            &json!({"event": event, "commit_id": head, "body": body}),
        )?;
        Ok(())
    }

    /// Posts a commit status. Test tooling only; real checks come from CI.
    pub fn set_commit_status(
        &self,
        remote: &str,
        sha: &str,
        state: &str,
        context: &str,
    ) -> Result<()> {
        let (owner, repo) = Self::split(remote)?;
        self.send_json(
            "POST",
            &format!("/repos/{owner}/{repo}/statuses/{sha}"),
            &json!({"state": state, "context": context, "description": "artidezi test"}),
        )?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct ReviewResponse {
    id: u64,
    /// Absent on review requests addressed to a team.
    #[serde(default)]
    user: Option<UserRef>,
    #[serde(default)]
    commit_id: String,
    #[serde(default)]
    body: String,
    state: String,
    #[serde(default)]
    dismissed: bool,
    #[serde(default)]
    submitted_at: Option<Timestamp>,
}
impl ReviewResponse {
    /// Pending drafts and review requests are not submitted reviews, so they carry no decision.
    fn is_submitted(&self) -> bool {
        !matches!(self.state.as_str(), "PENDING" | "REQUEST_REVIEW")
    }
    fn into_review(self) -> Result<MergeRequestReview> {
        let head_commit = CommitSha(self.commit_id);
        let Some(user) = self
            .user
            .filter(|_| self.id != 0 && head_commit.is_well_formed())
        else {
            return Err(ForgeError::Other("invalid Forgejo review receipt".into()));
        };
        // Unknown states stay `Other`, which the merge gate treats as a reason to stop.
        let state = match (self.state.as_str(), self.dismissed) {
            (_, true) => ReviewState::Dismissed,
            ("COMMENT", false) => ReviewState::Commented,
            ("APPROVED", false) => ReviewState::Approved,
            ("REQUEST_CHANGES", false) => ReviewState::ChangesRequested,
            _ => ReviewState::Other,
        };
        let author = user.actor();
        Ok(MergeRequestReview {
            state,
            id: self.id,
            author_login: author.login,
            head_commit,
            body: self.body,
            submitted_at: self.submitted_at,
            author_bot: author.bot,
        })
    }
}

fn transport_error(error: ureq::Error) -> ForgeError {
    if crate::connection_failed(&error) {
        ForgeError::Temporary(error.to_string())
    } else {
        ForgeError::Other(error.to_string())
    }
}

impl ForgeAdapter for ForgejoForge {
    fn protected_paths(&self) -> &'static [&'static str] {
        &[
            ".forgejo/workflows",
            ".gitea/workflows",
            ".github/workflows",
        ]
    }
    fn ci_log_candidate(&self, result: &CheckResult) -> bool {
        result.kind == CheckResultKind::CommitStatus
            && matches!(result.status.as_str(), "failure" | "error")
    }
    fn ci_job_logs(&self, remote: &str, head: &CommitSha, names: &[String]) -> Vec<CiJobLog> {
        ci_logs::collect(self, remote, head, names)
    }
    /// The token has no narrower workflow-free scope to fall back from.
    fn git_push_workflow_credentials(&self, remote: &str) -> Result<Option<HttpsCredentials>> {
        self.git_push_credentials(remote)
    }
    fn proposals_for_branch(&self, remote: &str, branch: &str) -> Result<Vec<MergeRequestInfo>> {
        let mut result = vec![];
        let mut seen = std::collections::BTreeSet::new();
        for page in 1..=10 {
            let values: Vec<PullResponse> = self.get_json(&format!(
                "/repos/{remote}/pulls?state=all&limit=100&page={page}"
            ))?;
            let count = values.len();
            for value in values {
                if !seen.insert(value.number) {
                    return Err(ForgeError::Other("inconsistent proposal listing".into()));
                }
                if value.source_branch() == branch {
                    result.push(self.get_merge_request(remote, value.number)?);
                }
            }
            if count < 100 {
                return Ok(result);
            }
        }
        Err(ForgeError::Other(
            "proposal listing exceeds 1000 entries".into(),
        ))
    }
    fn list_reviews(&self, remote: &str, number: u64) -> Result<Vec<MergeRequestReview>> {
        let mut result = vec![];
        let mut seen = std::collections::BTreeSet::new();
        for page in 1..=10 {
            let values: Vec<ReviewResponse> = self.get_json(&format!(
                "/repos/{remote}/pulls/{number}/reviews?limit=100&page={page}"
            ))?;
            let count = values.len();
            for value in values {
                if !seen.insert(value.id) {
                    return Err(ForgeError::Other("inconsistent review listing".into()));
                }
                if value.is_submitted() {
                    result.push(value.into_review()?);
                }
            }
            if count < 100 {
                return Ok(result);
            }
        }
        Err(ForgeError::Other(
            "review listing exceeds 1000 entries".into(),
        ))
    }
    fn create_comment_review(
        &self,
        remote: &str,
        number: u64,
        head: &CommitSha,
        body: &str,
    ) -> Result<MergeRequestReview> {
        let current = self.get_merge_request(remote, number)?;
        if current.head_commit != *head || current.state != MergeRequestState::Open || current.draft
        {
            return Err(ForgeError::Other("source changed before review".into()));
        }
        let response: ReviewResponse = serde_json::from_str(&self.send_json(
            "POST",
            &format!("/repos/{remote}/pulls/{number}/reviews"),
            &json!({"event":"COMMENT","commit_id":head,"body":body}),
        )?)
        .map_err(|e| ForgeError::Other(e.to_string()))?;
        let review = response.into_review()?;
        if review.author_login != self.bot_login
            || review.head_commit != *head
            || review.body != body
            || review.state != ReviewState::Commented
        {
            return Err(ForgeError::Other("unexpected review receipt".into()));
        }
        Ok(review)
    }

    fn create_approval_review(
        &self,
        remote: &str,
        number: u64,
        head: &CommitSha,
        body: &str,
    ) -> Result<MergeRequestReview> {
        if !self
            .approval_repositories
            .contains(&remote.to_ascii_lowercase())
        {
            return Err(ForgeError::Other(
                "source approval is not configured for this repository".into(),
            ));
        }
        let current = self.get_merge_request(remote, number)?;
        if current.head_commit != *head
            || current.state != MergeRequestState::Open
            || current.draft
            || !source_checks_permit(
                current.checks,
                self.without_checks
                    .approvals
                    .permits(remote, &current.author_login),
            )
            || current.author_login.eq_ignore_ascii_case(&self.bot_login)
        {
            return Err(ForgeError::Other(
                "source changed or is not eligible for approval".into(),
            ));
        }
        let response: ReviewResponse = serde_json::from_str(&self.send_json(
            "POST",
            &format!("/repos/{remote}/pulls/{number}/reviews"),
            &json!({"event":"APPROVED","commit_id":head,"body":body}),
        )?)
        .map_err(|e| ForgeError::Other(e.to_string()))?;
        let review = response.into_review()?;
        if review.author_login != self.bot_login
            || review.head_commit != *head
            || review.body != body
            || review.state != ReviewState::Approved
        {
            return Err(ForgeError::Other(
                "Forgejo approval receipt differs from requested review".into(),
            ));
        }
        Ok(review)
    }

    fn writes_allowed(&self) -> bool {
        true
    }
    fn merge_request_ref(&self, _remote: &str, number: u64) -> Result<String> {
        Ok(format!("refs/pull/{number}/head"))
    }
    fn clone_url(&self, remote: &str) -> String {
        format!("{}/{remote}.git", self.base_url)
    }

    fn git_credentials(&self, _remote: &str) -> Result<Option<HttpsCredentials>> {
        Ok(Some(HttpsCredentials {
            username: self.bot_login.clone(),
            token: self.token.clone(),
        }))
    }

    fn branch_head(&self, remote: &str, branch: &str) -> Result<CommitSha> {
        let (owner, repo) = Self::split(remote)?;
        let response: BranchResponse =
            self.get_json(&format!("/repos/{owner}/{repo}/branches/{branch}"))?;
        Ok(CommitSha(response.commit.id))
    }

    fn create_merge_request(
        &self,
        remote: &str,
        request: &NewMergeRequest,
    ) -> Result<MergeRequestInfo> {
        let (owner, repo) = Self::split(remote)?;
        // Forgejo derives draft state from a WIP title prefix.
        let title = if request.draft {
            format!("WIP: {}", request.title)
        } else {
            request.title.clone()
        };
        let body = self.send_json(
            "POST",
            &format!("/repos/{owner}/{repo}/pulls"),
            &json!({"title": title, "body": request.body, "head": request.source_branch, "base": request.target_branch}),
        )?;
        let pull: PullResponse =
            serde_json::from_str(&body).map_err(|e| ForgeError::Other(e.to_string()))?;
        self.info(owner, repo, pull)
    }

    fn update_merge_request(
        &self,
        remote: &str,
        number: u64,
        title: &str,
        body: &str,
    ) -> Result<()> {
        let (owner, repo) = Self::split(remote)?;
        self.send_json(
            "PATCH",
            &format!("/repos/{owner}/{repo}/pulls/{number}"),
            &json!({"title": title, "body": body}),
        )?;
        Ok(())
    }

    fn close_merge_request(
        &self,
        remote: &str,
        expected: &ExpectedProposal<'_>,
        comment: &str,
    ) -> Result<()> {
        let (owner, repo) = Self::split(remote)?;
        let number = expected.number;
        // Forgejo has no conditional close, so the proposal is rechecked right before each write.
        let require_expected = || {
            let current = self.get_merge_request(remote, number)?;
            if expected.matches(&current, &self.bot_login) {
                Ok(())
            } else {
                Err(ForgeError::Other(
                    "proposal is foreign, closed or changed; refusing to close it".into(),
                ))
            }
        };
        require_expected()?;
        self.send_json(
            "POST",
            &format!("/repos/{owner}/{repo}/issues/{number}/comments"),
            &json!({ "body": comment }),
        )?;
        require_expected()?;
        self.close_pull(remote, number, expected.head, None)
    }

    fn close_contained_merge_request(
        &self,
        remote: &str,
        expected: &ExpectedSource<'_>,
        comment: &str,
    ) -> Result<()> {
        let (owner, repo) = Self::split(remote)?;
        let number = expected.number;
        // Like a merge, this is only for authors a merge handler names, and Forgejo has no
        // conditional close: the pull request and its containment are rechecked before each write.
        let require_expected = || {
            let current = self.get_merge_request(remote, number)?;
            if current.state == MergeRequestState::Open
                && current.head_commit != *expected.head
                && expected.matches(&MergeRequestInfo {
                    head_commit: expected.head.clone(),
                    ..current.clone()
                })
            {
                return Err(ForgeError::HeadMoved {
                    expected: expected.head.clone(),
                    actual: current.head_commit,
                });
            }
            if !expected.matches(&current)
                || !self.merge_authors.permits(remote, &current.author_login)
            {
                return Err(ForgeError::Other(
                    "source pull request changed, closed or is not eligible for merging; refusing to close it".into(),
                ));
            }
            if self.branch_head(remote, expected.target_branch)? != *expected.target {
                return Err(ForgeError::Temporary(
                    "the target moved since its containment was checked".into(),
                ));
            }
            if !self.commit_contains(remote, expected.target, expected.head)? {
                return Err(ForgeError::Other(
                    "the target does not contain the source head; refusing to close it".into(),
                ));
            }
            Ok(())
        };
        require_expected()?;
        self.send_json(
            "POST",
            &format!("/repos/{owner}/{repo}/issues/{number}/comments"),
            &json!({ "body": comment }),
        )?;
        require_expected()?;
        self.close_pull(
            remote,
            number,
            expected.head,
            Some((expected.target_branch, expected.target)),
        )
    }

    fn observation_support(&self) -> ObservationSupport {
        ObservationSupport {
            threads: true,
            conditional_requests: false,
        }
    }

    fn list_threads(&self, remote: &str, since: Option<Timestamp>) -> Result<Vec<ObservedThread>> {
        let (owner, repo) = Self::split(remote)?;
        let path = match since {
            // `since` compares the update time. Without `type`, issues and pull requests both list.
            Some(since) => format!(
                "/repos/{owner}/{repo}/issues?state=all&since={}",
                crate::query_time(since)
            ),
            None => format!("/repos/{owner}/{repo}/issues?state=open"),
        };
        let mut seen = BTreeSet::new();
        let mut threads = Vec::new();
        for issue in self.get_all::<IssueResponse>(&path)? {
            // A listing that shifted can repeat an entry; the later copy is as new.
            if !seen.insert(issue.number) {
                continue;
            }
            let pull = issue.pull_request.as_ref();
            threads.push(ObservedThread {
                number: issue.number,
                pull_request: pull.is_some(),
                title: issue.title,
                body: issue.body.unwrap_or_default(),
                author: issue.user.actor(),
                open: issue.state == "open",
                merged: pull.is_some_and(|p| p.merged),
                draft: pull.is_some_and(|p| p.draft),
                created_at: issue.created_at,
                updated_at: issue.updated_at,
                closed_at: issue.closed_at,
                comments: issue.comments,
            });
        }
        Ok(threads)
    }

    fn list_comments_since(&self, remote: &str, since: Timestamp) -> Result<Vec<ObservedComment>> {
        let (owner, repo) = Self::split(remote)?;
        // Conversation comments of issues and pull requests; reviews are listed per pull request.
        self.get_all::<CommentResponse>(&format!(
            "/repos/{owner}/{repo}/issues/comments?since={}",
            crate::query_time(since)
        ))?
        .into_iter()
        .map(|comment| comment.into_comment(None))
        .collect()
    }

    fn list_thread_comments(&self, remote: &str, number: u64) -> Result<Vec<ObservedComment>> {
        let (owner, repo) = Self::split(remote)?;
        // This endpoint has no pages: it returns every comment.
        let comments: Vec<CommentResponse> =
            self.get_json(&format!("/repos/{owner}/{repo}/issues/{number}/comments"))?;
        comments
            .into_iter()
            .map(|comment| comment.into_comment(Some(number)))
            .collect()
    }

    fn pull_request_target(&self, remote: &str, number: u64) -> Result<String> {
        let (owner, repo) = Self::split(remote)?;
        let pull: PullResponse = self.get_json(&format!("/repos/{owner}/{repo}/pulls/{number}"))?;
        if pull.number != number || pull.base.name.is_empty() {
            return Err(ForgeError::Other(
                "forge returned another or an incomplete pull request".into(),
            ));
        }
        Ok(pull.base.name)
    }

    /// A copy whose requests end by `deadline`. Forgejo and Gitea keep no backoff, so its lane is
    /// the adapter's own.
    fn improvement_client(
        &self,
        deadline: crate::Deadline,
    ) -> Option<Box<dyn crate::ImprovementClient + '_>> {
        let copy = Self {
            deadline: deadline.clone(),
            ..self.clone()
        };
        Some(Box::new(crate::SameLane(Box::new(copy), deadline)))
    }
    fn issue_writes_allowed_for(&self, remote: &str) -> bool {
        self.issue_writes.permits(remote)
    }

    fn list_open_issues_with_label(&self, remote: &str, label: &str) -> Result<Vec<Issue>> {
        let (owner, repo) = Self::split(remote)?;
        // Forgejo ignores a label filter naming no existing label and lists every issue instead.
        if self.label_id(owner, repo, label)?.is_none() {
            return Ok(Vec::new());
        }
        let records: Vec<IssueRecord> = self.get_all_stable(
            &format!(
                "/repos/{owner}/{repo}/issues?state=open&type=issues&labels={}",
                crate::encode_component(label)
            ),
            |record: &IssueRecord| (record.number, record.updated_at),
        )?;
        let mut seen = BTreeSet::new();
        let mut issues = Vec::new();
        for record in records {
            if record.pull_request.is_some() || !seen.insert(record.number) {
                continue;
            }
            let issue = record.into_issue()?;
            if issue.state == IssueState::Open && issue.has_label(label) {
                issues.push(issue);
            }
        }
        Ok(issues)
    }

    fn list_closed_issues_with_label(
        &self,
        remote: &str,
        label: &str,
        since: Timestamp,
    ) -> Result<Vec<Issue>> {
        let (owner, repo) = Self::split(remote)?;
        if self.label_id(owner, repo, label)?.is_none() {
            return Ok(Vec::new());
        }
        // `since` compares the update time, which a close moves to the closing time or later.
        let records: Vec<IssueRecord> = self.get_all_stable(
            &format!(
                "/repos/{owner}/{repo}/issues?state=closed&type=issues&labels={}&since={}",
                crate::encode_component(label),
                crate::query_day(since)
            ),
            |record: &IssueRecord| (record.number, record.updated_at),
        )?;
        let mut seen = BTreeSet::new();
        let mut issues = Vec::new();
        for record in records {
            if record.pull_request.is_some() || !seen.insert(record.number) {
                continue;
            }
            let issue = record.into_issue()?;
            if issue.closed_at().is_some_and(|at| at >= since) && issue.has_label(label) {
                issues.push(issue);
            }
        }
        Ok(issues)
    }

    fn get_issue(&self, remote: &str, number: u64) -> Result<IssueLookup> {
        let (owner, repo) = Self::split(remote)?;
        let path = format!("/repos/{owner}/{repo}/issues/{number}");
        let (status, body) = self.get_status(&path)?;
        match status {
            200..=299 => {
                let record: IssueRecord = serde_json::from_str(&body)
                    .map_err(|e| ForgeError::Other(format!("{path}: bad JSON: {e}")))?;
                if record.number != number {
                    return Err(ForgeError::Other(format!(
                        "{path}: Forgejo returned another issue"
                    )));
                }
                Ok(IssueLookup::Found(record.into_issue()?))
            }
            401 | 403 => Ok(IssueLookup::Inaccessible(format!(
                "Forgejo refused the read with HTTP {status}"
            ))),
            404 | 410 => {
                // Forgejo also answers 404 for an existing issue when the issues unit is disabled
                // or its access is denied while the repository stays readable. Only a successful
                // issue listing of the same repository tells that the issue itself is gone; that
                // listing answers 404 as well when issues are not readable.
                let listing = format!("/repos/{owner}/{repo}/issues?state=all&type=issues&limit=1");
                let (status, body) = self.get_status(&listing)?;
                match status {
                    200..=299 => Ok(IssueLookup::Gone),
                    401 | 403 | 404 | 410 => Ok(IssueLookup::Inaccessible(format!(
                        "the issue was not found and the repository's issue listing answered \
                         HTTP {status}, so its issues are not readable"
                    ))),
                    _ => {
                        self.check(status, &body, &listing)?;
                        Err(ForgeError::Other(format!(
                            "{listing}: unexpected HTTP {status}"
                        )))
                    }
                }
            }
            _ => {
                self.check(status, &body, &path)?;
                Err(ForgeError::Other(format!(
                    "{path}: unexpected HTTP {status}"
                )))
            }
        }
    }

    fn find_own_issues_with_marker(
        &self,
        remote: &str,
        marker: &str,
        since: Timestamp,
    ) -> Result<Vec<Issue>> {
        let (owner, repo) = Self::split(remote)?;
        // `since` compares the update time, which is never before the creation time.
        let records: Vec<IssueRecord> = self.get_all_stable(
            &format!(
                "/repos/{owner}/{repo}/issues?state=all&type=issues&created_by={}&since={}",
                crate::encode_component(&self.bot_login),
                crate::query_time(since)
            ),
            |record: &IssueRecord| (record.number, record.updated_at),
        )?;
        let mut seen = BTreeSet::new();
        let mut issues = Vec::new();
        for record in records {
            if record.pull_request.is_some() || !seen.insert(record.number) {
                continue;
            }
            let issue = record.into_issue()?;
            if issue.author.login.eq_ignore_ascii_case(&self.bot_login)
                && issue.body.contains(marker)
            {
                issues.push(issue);
            }
        }
        Ok(issues)
    }

    fn list_issue_comments(
        &self,
        remote: &str,
        number: u64,
        since: Option<Timestamp>,
    ) -> Result<Vec<IssueComment>> {
        let (owner, repo) = Self::split(remote)?;
        // This endpoint has no pages: it returns every comment, oldest first.
        let path = match since {
            Some(since) => format!(
                "/repos/{owner}/{repo}/issues/{number}/comments?since={}",
                crate::query_time(since)
            ),
            None => format!("/repos/{owner}/{repo}/issues/{number}/comments"),
        };
        let comments: Vec<IssueCommentRecord> = self.get_json(&path)?;
        Ok(comments
            .into_iter()
            .map(|comment| comment.into_comment(number))
            .collect())
    }

    fn create_issue(&self, remote: &str, issue: &NewIssue) -> Result<Issue> {
        self.issue_writes.require(remote)?;
        let (owner, repo) = Self::split(remote)?;
        let label = self.ensure_label(owner, repo, &issue.label)?;
        let record: IssueRecord = serde_json::from_str(&self.send_json(
            "POST",
            &format!("/repos/{owner}/{repo}/issues"),
            &json!({"title": issue.title, "body": issue.body, "labels": [label]}),
        )?)
        .map_err(|e| ForgeError::Other(format!("issue receipt: bad JSON: {e}")))?;
        let created = record.into_issue()?;
        if !created.author.login.eq_ignore_ascii_case(&self.bot_login)
            || created.title != issue.title
            || created.state != IssueState::Open
            || !created.has_label(&issue.label)
        {
            return Err(ForgeError::Other(
                "Forgejo issue receipt differs from the requested issue".into(),
            ));
        }
        Ok(created)
    }

    fn comment_on_issue(&self, remote: &str, number: u64, body: &str) -> Result<IssueComment> {
        self.issue_writes.require(remote)?;
        let (owner, repo) = Self::split(remote)?;
        self.own_issue(remote, number)?;
        let record: IssueCommentRecord = serde_json::from_str(&self.send_json(
            "POST",
            &format!("/repos/{owner}/{repo}/issues/{number}/comments"),
            &json!({ "body": body }),
        )?)
        .map_err(|e| ForgeError::Other(format!("comment receipt: bad JSON: {e}")))?;
        let comment = record.into_comment(number);
        if comment.id == 0 || !comment.author.login.eq_ignore_ascii_case(&self.bot_login) {
            return Err(ForgeError::Other(
                "Forgejo comment receipt differs from the requested comment".into(),
            ));
        }
        Ok(comment)
    }

    fn close_issue(&self, remote: &str, number: u64) -> Result<Issue> {
        self.issue_writes.require(remote)?;
        let (owner, repo) = Self::split(remote)?;
        let current = self.own_issue(remote, number)?;
        if current.state != IssueState::Open {
            return Ok(current);
        }
        let record: IssueRecord = serde_json::from_str(&self.send_json(
            "PATCH",
            &format!("/repos/{owner}/{repo}/issues/{number}"),
            &json!({"state": "closed"}),
        )?)
        .map_err(|e| ForgeError::Other(format!("issue receipt: bad JSON: {e}")))?;
        let closed = record.into_issue()?;
        if closed.number != number || !matches!(closed.state, IssueState::Closed { .. }) {
            return Err(ForgeError::Other(
                "Forgejo did not confirm closing the issue".into(),
            ));
        }
        Ok(closed)
    }

    fn get_merge_request(&self, remote: &str, number: u64) -> Result<MergeRequestInfo> {
        let (owner, repo) = Self::split(remote)?;
        let pull: PullResponse = self.get_json(&format!("/repos/{owner}/{repo}/pulls/{number}"))?;
        self.info(owner, repo, pull)
    }

    fn list_open_merge_requests(
        &self,
        remote: &str,
        author: Option<&str>,
    ) -> Result<Vec<MergeRequestInfo>> {
        let (owner, repo) = Self::split(remote)?;
        let mut result = vec![];
        for page in 1..=20u32 {
            let pulls: Vec<PullResponse> = self.get_json(&format!(
                "/repos/{owner}/{repo}/pulls?state=open&limit=50&page={page}"
            ))?;
            let done = pulls.len() < 50;
            for pull in pulls {
                if let Some(author) = author
                    && pull.user.login != author
                {
                    continue;
                }
                result.push(self.info(owner, repo, pull)?);
            }
            if done {
                return Ok(result);
            }
        }
        Err(ForgeError::Other(
            "open PR listing exceeds the 1,000-PR limit; refusing an incomplete discovery scan"
                .into(),
        ))
    }

    fn merge(
        &self,
        remote: &str,
        number: u64,
        expected_head: &CommitSha,
        method: MergeMethod,
    ) -> Result<CommitSha> {
        let (owner, repo) = Self::split(remote)?;
        let info = self.get_merge_request(remote, number)?;
        if info.state != MergeRequestState::Open {
            return Err(ForgeError::NotMergeable(number, "not open".into()));
        }
        if &info.head_commit != expected_head {
            return Err(ForgeError::HeadMoved {
                expected: expected_head.clone(),
                actual: info.head_commit,
            });
        }
        // ArtiDezi's own proposals follow their delivery mode, and merge only with green checks.
        // Anyone else's pull request is a source merge, allowed only for an author a merge handler
        // names, with green checks (or, where a handler opted in, none at all).
        let permitted = if info.author_login.eq_ignore_ascii_case(&self.bot_login) {
            info.checks == ChecksState::Success
        } else {
            self.merge_authors.permits(remote, &info.author_login)
                && source_checks_permit(
                    info.checks,
                    self.without_checks
                        .merges
                        .permits(remote, &info.author_login),
                )
        };
        if info.draft || !permitted {
            return Err(ForgeError::Other(
                "source changed or is not eligible for merging".into(),
            ));
        }
        let do_what = match method {
            MergeMethod::Merge => "merge",
            MergeMethod::Rebase => "rebase",
        };
        let path = format!("/repos/{owner}/{repo}/pulls/{number}/merge");
        // `head_commit_id` makes Forgejo refuse the merge if the head moved after the read above.
        let payload = json!({"Do": do_what, "head_commit_id": expected_head.as_str(), "delete_branch_after_merge": false});
        for attempt in 1..=MERGE_ATTEMPTS {
            let mut response = self
                .agent
                .post(self.api(&path))
                .header("Authorization", &self.auth())
                .send_json(&payload)
                .map_err(transport_error)?;
            let status = response.status().as_u16();
            let body = response
                .body_mut()
                .read_to_string()
                .map_err(transport_error)?;
            match status {
                200..=299 => break,
                405 if body.contains("Please try again later") && attempt < MERGE_ATTEMPTS => {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
                409 if body.contains("head out of date") => {
                    return Err(ForgeError::HeadMoved {
                        expected: expected_head.clone(),
                        actual: self.get_merge_request(remote, number)?.head_commit,
                    });
                }
                // Still calculating mergeability after every attempt above.
                405 if body.contains("Please try again later") => {
                    return Err(ForgeError::Temporary(format!(
                        "{path}: HTTP {status}: {}",
                        body.trim()
                    )));
                }
                405 | 409 => return Err(ForgeError::NotMergeable(number, body.trim().to_owned())),
                _ => self.check(status, &body, &path)?,
            }
        }
        let merged = self.get_merge_request(remote, number)?;
        match merged.merge_commit {
            Some(commit)
                if merged.state == MergeRequestState::Merged
                    && merged.head_commit == *expected_head
                    && commit.is_well_formed() =>
            {
                Ok(commit)
            }
            _ => Err(ForgeError::Temporary(
                "Forgejo did not confirm the merge of the expected head".into(),
            )),
        }
    }

    fn tag_commit(&self, remote: &str, name: &str) -> Result<Option<CommitSha>> {
        #[derive(Deserialize)]
        struct Tag {
            commit: TagCommit,
        }
        #[derive(Deserialize)]
        struct TagCommit {
            sha: String,
        }
        let (owner, repo) = Self::split(remote)?;
        match self.get_json::<Tag>(&format!("/repos/{owner}/{repo}/tags/{name}")) {
            Ok(tag) => Ok(Some(CommitSha(tag.commit.sha))),
            Err(ForgeError::NotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn create_tag(&self, remote: &str, name: &str, commit: &CommitSha) -> Result<()> {
        let (owner, repo) = Self::split(remote)?;
        let path = format!("/repos/{owner}/{repo}/tags");
        let mut response = self
            .agent
            .post(self.api(&path))
            .header("Authorization", &self.auth())
            .send_json(json!({"tag_name": name, "target": commit.as_str()}))
            .map_err(transport_error)?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(transport_error)?;
        if status == 409 {
            return Err(ForgeError::Other(format!("tag {name} already exists")));
        }
        self.check(status, &body, &path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    struct Stub {
        head: String,
        state: &'static str,
        push_before_close: Option<String>,
        fail_reopen: bool,
        comments: usize,
    }

    fn pull(stub: &Stub) -> Value {
        json!({"number":5,"html_url":"http://forge.invalid/o/r/pulls/5","title":"Adapt","body":"","user":{"login":"artidezi"},
            "head":{"ref":"artidezi/task","sha":stub.head},"base":{"ref":"main","sha":"b".repeat(40)},"state":stub.state,"merged":false})
    }

    /// Loopback Forgejo-shaped API for the proposal-close race; one request per connection.
    fn serve(stub: Arc<Mutex<Stub>>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut parts = line.split_whitespace();
                let (method, path) = (
                    parts.next().unwrap().to_owned(),
                    parts.next().unwrap().to_owned(),
                );
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let mut stub = stub.lock().unwrap();
                let (status, reply) = match (method.as_str(), path.as_str()) {
                    ("GET", "/api/v1/repos/o/r/pulls/5") => (200, pull(&stub)),
                    ("GET", p) if p.contains("/status?") => {
                        (200, json!({"state":"","statuses":[]}))
                    }
                    ("POST", "/api/v1/repos/o/r/issues/5/comments") => {
                        stub.comments += 1;
                        (201, json!({}))
                    }
                    ("PATCH", "/api/v1/repos/o/r/pulls/5") if body["state"] == "closed" => {
                        if let Some(pushed) = stub.push_before_close.take() {
                            stub.head = pushed;
                        }
                        stub.state = "closed";
                        (201, pull(&stub))
                    }
                    ("PATCH", "/api/v1/repos/o/r/pulls/5") if stub.fail_reopen => {
                        (422, json!({"message":"cannot reopen"}))
                    }
                    ("PATCH", "/api/v1/repos/o/r/pulls/5") => {
                        stub.state = "open";
                        (201, pull(&stub))
                    }
                    _ => panic!("unexpected stub request: {method} {path}"),
                };
                let reply = reply.to_string();
                write!(stream, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
            }
        });
        url
    }

    /// Loopback API answering GETs from `routes` by path and query, with `X-Total-Count`.
    fn serve_listing(routes: Vec<(String, usize, Value)>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let path = line.split_whitespace().nth(1).unwrap().to_owned();
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                }
                let (total, reply) = routes
                    .iter()
                    .find(|(route, ..)| path.ends_with(route.as_str()))
                    .map(|(_, total, reply)| (*total, reply.to_string()))
                    .unwrap_or_else(|| panic!("unexpected stub request: {path}"));
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Total-Count: {total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
            }
        });
        url
    }

    fn issue(number: u64, login: &str, id: i64, kind: Option<&str>, pull: bool) -> Value {
        let mut issue = json!({"number": number, "title": "Crash", "body": "text",
            "user": {"login": login, "id": id}, "state": "open",
            "created_at": "2026-01-01T10:00:00+02:00", "updated_at": "2026-01-02T00:00:00Z",
            "closed_at": null, "comments": 2});
        if let Some(kind) = kind {
            issue["user"]["type"] = json!(kind);
        }
        if pull {
            issue["pull_request"] = json!({"merged": false, "draft": true});
        }
        issue
    }

    #[test]
    fn merged_proposals_with_deleted_heads_keep_their_branch_in_gets_and_listings() {
        let response = json!({
            "number": 5, "html_url": "http://forge.invalid/o/r/pulls/5", "title": "Adapt",
            "user": {"login": "artidezi"}, "state": "closed", "merged": true,
            "head": {"ref": "refs/pull/5/head", "label": "artidezi/task", "sha": "a".repeat(40)},
            "base": {"ref": "main", "sha": "b".repeat(40)}
        });
        let url = serve_listing(vec![
            ("/pulls/5".into(), 1, response.clone()),
            (
                "/pulls?state=all&limit=100&page=1".into(),
                1,
                json!([response]),
            ),
        ]);
        let forge = ForgejoForge::new(&url, "token", "artidezi");
        let found = forge.get_merge_request("o/r", 5).unwrap();
        assert_eq!(found.source_branch, "artidezi/task");
        assert_eq!(found.state, MergeRequestState::Merged);
        assert_eq!(
            forge
                .proposals_for_branch("o/r", "artidezi/task")
                .unwrap()
                .len(),
            1
        );
        for (state, merged, head, label) in [
            ("open", false, "refs/pull/5/head", Some("artidezi/task")),
            ("closed", false, "refs/pull/5/head", Some("artidezi/task")),
            ("closed", true, "refs/pull/6/head", Some("artidezi/task")),
            (
                "closed",
                true,
                "refs/pull/5/head",
                Some("fork:artidezi/task"),
            ),
            (
                "closed",
                true,
                "refs/pull/5/head",
                Some("refs/heads/artidezi/task"),
            ),
            ("closed", true, "refs/pull/5/head", Some("")),
            ("closed", true, "refs/pull/5/head", None),
        ] {
            let mut pull: PullResponse = serde_json::from_value(response.clone()).unwrap();
            pull.state = state.into();
            pull.merged = merged;
            pull.head.name = head.into();
            pull.head.label = label.map(str::to_owned);
            assert_eq!(pull.source_branch(), head);
        }
    }

    #[test]
    fn observation_lists_every_page_and_marks_system_and_bot_accounts() {
        let first: Vec<Value> = (1..=50).map(|n| issue(n, "ann", 7, None, false)).collect();
        let url = serve_listing(vec![
            (
                "/issues?state=open&limit=50&page=1".into(),
                52,
                Value::Array(first),
            ),
            (
                "/issues?state=open&limit=50&page=2".into(),
                52,
                json!([
                    issue(51, "forgejo-actions", -2, None, false),
                    issue(52, "renovate", 9, Some("Bot"), true)
                ]),
            ),
            (
                "/issues/comments?since=2026-01-01T00:00:00Z&limit=50&page=1".into(),
                1,
                json!([{"id": 3, "user": {"login": "bob", "id": 4},
                    "created_at": "2026-01-03T00:00:00Z", "updated_at": "2026-01-03T00:00:00Z",
                    "issue_url": "", "pull_request_url": "http://forge.invalid/api/v1/repos/o/r/pulls/52"}]),
            ),
        ]);
        let forge = ForgejoForge::new(&url, "token", "artidezi");
        let threads = forge.list_threads("o/r", None).unwrap();
        assert_eq!(threads.len(), 52);
        let first = &threads[0];
        assert!(!first.author.bot && !first.pull_request && first.open);
        assert_eq!(first.created_at, "2026-01-01T08:00:00Z".parse().unwrap());
        assert_eq!(first.comments, 2);
        // The Actions user has a negative ID; Gitea marks bot users by type.
        assert!(threads[50].author.bot);
        assert!(threads[51].author.bot && threads[51].pull_request && threads[51].draft);

        let since = "2026-01-01T00:00:00Z".parse().unwrap();
        let comments = forge.list_comments_since("o/r", since).unwrap();
        assert_eq!((comments[0].number, comments[0].author.bot), (52, false));
    }

    #[test]
    fn a_listing_that_changes_size_while_paged_is_incomplete() {
        let first: Vec<Value> = (1..=50).map(|n| issue(n, "ann", 7, None, false)).collect();
        let url = serve_listing(vec![
            (
                "/issues?state=open&limit=50&page=1".into(),
                52,
                Value::Array(first),
            ),
            (
                "/issues?state=open&limit=50&page=2".into(),
                53,
                json!([issue(51, "ann", 7, None, false)]),
            ),
        ]);
        let forge = ForgejoForge::new(&url, "token", "artidezi");
        let error = forge.list_threads("o/r", None).unwrap_err();
        assert!(error.is_temporary(), "{error}");
    }

    #[test]
    fn a_listing_larger_than_one_read_is_refused_at_its_first_page() {
        // Any second page would panic the stub and fail the read as an outage instead.
        let first: Vec<Value> = (1..=50).map(|n| issue(n, "ann", 7, None, false)).collect();
        let url = serve_listing(vec![(
            "/issues?state=all&since=2026-01-01T00:00:00Z&limit=50&page=1".into(),
            2_001,
            Value::Array(first),
        )]);
        let forge = ForgejoForge::new(&url, "token", "artidezi");
        let since = "2026-01-01T00:00:00Z".parse().unwrap();
        let error = forge.list_threads("o/r", Some(since)).unwrap_err();
        assert!(matches!(error, ForgeError::TooLarge(_)), "{error}");
        assert!(!error.is_temporary());
    }

    #[test]
    fn only_outages_are_temporary() {
        let forge = ForgejoForge::new("http://127.0.0.1:1", "token", "bot");
        for (status, temporary) in [
            (400, false),
            (401, false),
            (403, false),
            (404, false),
            (405, false),
            (409, false),
            (422, false),
            (408, true),
            (429, true),
            (500, true),
            (502, true),
            (503, true),
            (504, true),
        ] {
            let error = forge.check(status, "", "/x").unwrap_err();
            assert_eq!(error.is_temporary(), temporary, "{status}: {error}");
        }
        // Nothing listens on this port.
        let error = forge.get_merge_request("o/r", 1).unwrap_err();
        assert!(matches!(error, ForgeError::Temporary(_)), "{error}");
        // A server that drops the connection instead of answering.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                drop(stream);
            }
        });
        let forge = ForgejoForge::new(&url, "token", "bot");
        let error = forge.get_merge_request("o/r", 1).unwrap_err();
        assert!(matches!(error, ForgeError::Temporary(_)), "{error}");
    }

    #[test]
    fn statuses_are_green_only_when_every_latest_context_passed() {
        let summary = |states: &[&str]| {
            let statuses: Vec<StatusEntry> = states
                .iter()
                .enumerate()
                .map(|(i, state)| StatusEntry {
                    context: format!("ci/{i}"),
                    status: (*state).into(),
                    target_url: String::new(),
                })
                .collect();
            summarize_statuses(&statuses)
        };
        assert_eq!(summary(&[]), ChecksState::Absent);
        assert_eq!(summary(&["success", "skipped"]), ChecksState::Success);
        assert_eq!(summary(&["skipped"]), ChecksState::Inconclusive);
        assert_eq!(summary(&["success", "pending"]), ChecksState::Pending);
        assert_eq!(summary(&["failure", "pending"]), ChecksState::Pending);
        assert_eq!(summary(&["success", "something-new"]), ChecksState::Pending);
        for failed in ["failure", "error", "warning"] {
            assert_eq!(summary(&["success", failed]), ChecksState::Failure);
        }
    }

    #[test]
    fn a_push_racing_the_close_reopens_the_proposal_at_the_new_head() {
        for fail_reopen in [false, true] {
            let head = CommitSha("c".repeat(40));
            let pushed = "d".repeat(40);
            let stub = Arc::new(Mutex::new(Stub {
                head: head.0.clone(),
                state: "open",
                push_before_close: Some(pushed.clone()),
                fail_reopen,
                comments: 0,
            }));
            let forge = ForgejoForge::new(&serve(stub.clone()), "token", "artidezi");
            let expected = ExpectedProposal {
                number: 5,
                source_branch: "artidezi/task",
                target_branch: "main",
                head: &head,
            };
            let error = forge
                .close_merge_request("o/r", &expected, "Superseded.")
                .unwrap_err()
                .to_string();
            let stub = stub.lock().unwrap();
            assert_eq!(stub.head, pushed);
            assert_eq!(stub.comments, 1);
            if fail_reopen {
                assert!(error.contains("could not be reopened"), "{error}");
                assert_eq!(stub.state, "closed");
            } else {
                assert!(error.contains("reopened it"), "{error}");
                assert_eq!(stub.state, "open");
            }
        }
    }

    /// Loopback API answering each `(method, path)` with a fixed status and body.
    fn serve_routes(routes: Vec<(&'static str, String, u16, Value)>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut parts = line.split_whitespace();
                let (method, path) = (parts.next().unwrap(), parts.next().unwrap());
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                }
                let (status, reply) = routes
                    .iter()
                    .find(|(m, p, ..)| *m == method && *p == path)
                    .map(|(_, _, status, reply)| (*status, reply.to_string()))
                    .unwrap_or_else(|| panic!("unexpected stub request: {method} {path}"));
                write!(stream, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nX-Total-Count: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
            }
        });
        url
    }

    /// Loopback API whose listing pages change between requests: each path answers its replies
    /// in order, `(X-Total-Count, body)`, repeating the last one. Returns the URL and the paths
    /// requested.
    fn serve_sequences(
        routes: Vec<(String, Vec<(usize, Value)>)>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requested = Arc::new(Mutex::new(Vec::new()));
        let log = requested.clone();
        std::thread::spawn(move || {
            let mut served: BTreeMap<String, usize> = BTreeMap::new();
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let path = line.split_whitespace().nth(1).unwrap().to_owned();
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                }
                let replies = &routes
                    .iter()
                    .find(|(p, _)| *p == path)
                    .unwrap_or_else(|| panic!("unexpected stub request: {path}"))
                    .1;
                let count = served.entry(path.clone()).or_default();
                let (total, reply) = &replies[(*count).min(replies.len() - 1)];
                *count += 1;
                log.lock().unwrap().push(path);
                let reply = reply.to_string();
                write!(stream, "HTTP/1.1 200 X\r\nContent-Type: application/json\r\nX-Total-Count: {total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
            }
        });
        (url, requested)
    }

    #[test]
    fn paged_issue_listings_start_over_when_an_earlier_page_changes() {
        let label = "artidezi-improvement";
        let issues = |numbers: &mut dyn Iterator<Item = u64>| {
            json!(
                numbers
                    .map(|n| issue_record(n, "artidezi", "open", &[label]))
                    .collect::<Vec<_>>()
            )
        };
        let page = |n: u32| {
            format!(
                "/api/v1/repos/o/r/issues?state=open&type=issues&labels={label}&limit=50&page={n}"
            )
        };
        // Between the first two page requests #1 closes and the older #99 gets the label: the
        // size stays 51, but page two shifts by one and #51 would be missed.
        let (url, requested) = serve_sequences(vec![
            (
                "/api/v1/repos/o/r/labels?limit=50&page=1".into(),
                vec![(1, json!([{"id": 1, "name": label}]))],
            ),
            (
                page(1),
                vec![(51, issues(&mut (1..=50))), (51, issues(&mut (2..=51)))],
            ),
            (page(2), vec![(51, issues(&mut [99].into_iter()))]),
        ]);
        let forge = ForgejoForge::new(&url, "token", "artidezi");
        let listed: Vec<u64> = forge
            .list_open_issues_with_label("o/r", label)
            .unwrap()
            .iter()
            .map(|issue| issue.number)
            .collect();
        assert_eq!(listed, (2..=51).chain([99]).collect::<Vec<_>>());
        // Pages 1, 2, page 1 again (changed), then 1, 2 and both again (unchanged).
        let pages: Vec<String> = requested
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.contains("/issues?"))
            .cloned()
            .collect();
        assert_eq!(pages, [1, 2, 1, 1, 2, 1, 2].map(page));

        // The same swap, undone before page one is read again: page one lists the same issues,
        // but #1's `updated_at` moved with its close and reopen, and page two lists #51 again.
        let reopened = {
            let mut page = issues(&mut (1..=50));
            page[0]["updated_at"] = json!("2026-01-03T00:00:00Z");
            page
        };
        let (url, requested) = serve_sequences(vec![
            (
                "/api/v1/repos/o/r/labels?limit=50&page=1".into(),
                vec![(1, json!([{"id": 1, "name": label}]))],
            ),
            (page(1), vec![(51, issues(&mut (1..=50))), (51, reopened)]),
            (
                page(2),
                vec![
                    (51, issues(&mut [99].into_iter())),
                    (51, issues(&mut [51].into_iter())),
                ],
            ),
        ]);
        let forge = ForgejoForge::new(&url, "token", "artidezi");
        let listed: Vec<u64> = forge
            .list_open_issues_with_label("o/r", label)
            .unwrap()
            .iter()
            .map(|issue| issue.number)
            .collect();
        assert_eq!(listed, (1..=51).collect::<Vec<_>>());
        let pages = requested
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.contains("/issues?"))
            .count();
        assert_eq!(pages, 7);

        // A listing that keeps changing is a temporary error; a single page needs no second read.
        let (url, _) = serve_sequences(vec![
            (
                "/api/v1/repos/o/r/labels?limit=50&page=1".into(),
                vec![(1, json!([{"id": 1, "name": label}]))],
            ),
            (
                page(1),
                (0..10)
                    .map(|n| (51, issues(&mut (n + 1..=n + 50))))
                    .collect(),
            ),
            (page(2), vec![(51, issues(&mut [99].into_iter()))]),
        ]);
        let forge = ForgejoForge::new(&url, "token", "artidezi");
        assert!(matches!(
            forge.list_open_issues_with_label("o/r", label),
            Err(ForgeError::Temporary(_))
        ));
        let (url, requested) = serve_sequences(vec![
            (
                "/api/v1/repos/o/r/labels?limit=50&page=1".into(),
                vec![(1, json!([{"id": 1, "name": label}]))],
            ),
            (page(1), vec![(2, issues(&mut (1..=2)))]),
        ]);
        let forge = ForgejoForge::new(&url, "token", "artidezi");
        assert_eq!(
            forge
                .list_open_issues_with_label("o/r", label)
                .unwrap()
                .len(),
            2
        );
        assert_eq!(requested.lock().unwrap().len(), 2);
    }

    #[test]
    fn closed_issue_listings_keep_issues_closed_since_and_stay_complete() {
        let label = "artidezi-improvement";
        let since = Timestamp::parse_rfc3339("2026-01-02T00:00:00Z").unwrap();
        let closed = |numbers: &mut dyn Iterator<Item = u64>| {
            json!(
                numbers
                    .map(|n| issue_record(n, "artidezi", "closed", &[label]))
                    .collect::<Vec<_>>()
            )
        };
        let page = |n: u32| {
            format!(
                "/api/v1/repos/o/r/issues?state=closed&type=issues&labels={label}&since=2026-01-02T00:00:00Z&limit=50&page={n}"
            )
        };
        // #1 closed before `since`, updated since; #2 lost its label; #3 is listed although open.
        let mut first = closed(&mut (1..=50));
        first[0]["closed_at"] = json!("2026-01-01T00:00:00Z");
        first[1]["labels"] = json!([]);
        first[2] = issue_record(3, "artidezi", "open", &[label]);
        // Page one changes between its reads: the listing starts over.
        let mut changed = first.clone();
        changed[4]["updated_at"] = json!("2026-01-03T00:00:00Z");
        let (url, requested) = serve_sequences(vec![
            (
                "/api/v1/repos/o/r/labels?limit=50&page=1".into(),
                vec![(1, json!([{"id": 1, "name": label}]))],
            ),
            (page(1), vec![(51, first), (51, changed)]),
            (page(2), vec![(51, closed(&mut [51].into_iter()))]),
        ]);
        let forge = ForgejoForge::new(&url, "token", "artidezi");
        let listed: Vec<u64> = forge
            .list_closed_issues_with_label("o/r", label, since)
            .unwrap()
            .iter()
            .map(|issue| issue.number)
            .collect();
        assert_eq!(listed, (4..=51).collect::<Vec<_>>());
        let pages: Vec<String> = requested
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.contains("/issues?"))
            .cloned()
            .collect();
        assert_eq!(pages, [1, 2, 1, 1, 2, 1, 2].map(page));

        // A label that does not exist lists nothing, without a filter Forgejo would ignore.
        let (url, requested) = serve_sequences(vec![(
            "/api/v1/repos/o/r/labels?limit=50&page=1".into(),
            vec![(0, json!([]))],
        )]);
        let forge = ForgejoForge::new(&url, "token", "artidezi");
        assert!(
            forge
                .list_closed_issues_with_label("o/r", label, since)
                .unwrap()
                .is_empty()
        );
        assert_eq!(requested.lock().unwrap().len(), 1);
    }

    fn issue_record(number: u64, login: &str, state: &str, labels: &[&str]) -> Value {
        json!({"number": number, "html_url": format!("http://forge.invalid/o/r/issues/{number}"),
            "title": "Debt", "body": "text", "user": {"login": login, "id": 3}, "state": state,
            "labels": labels.iter().map(|name| json!({"id": 1, "name": name})).collect::<Vec<_>>(),
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z",
            "closed_at": if state == "closed" { json!("2026-01-02T00:00:00Z") } else { Value::Null }})
    }

    #[test]
    fn issue_reads_tell_closed_gone_and_inaccessible_apart() {
        let listing =
            |repo: &str| format!("/api/v1/repos/o/{repo}/issues?state=all&type=issues&limit=1");
        let url = serve_routes(vec![
            (
                "GET",
                "/api/v1/repos/o/r/issues/1".into(),
                200,
                issue_record(1, "artidezi", "closed", &["Artidezi-Improvement"]),
            ),
            (
                "GET",
                "/api/v1/repos/o/r/issues/2".into(),
                404,
                json!({"message": "not found"}),
            ),
            (
                "GET",
                "/api/v1/repos/o/r/issues/3".into(),
                403,
                json!({"message": "forbidden"}),
            ),
            ("GET", listing("r"), 200, json!([])),
            // The issues unit is disabled or denied: the repository stays readable, but the
            // issue and the issue listing both answer 404.
            (
                "GET",
                "/api/v1/repos/o/no-issues/issues/2".into(),
                404,
                json!({"message": "not found"}),
            ),
            (
                "GET",
                listing("no-issues"),
                404,
                json!({"message": "not found"}),
            ),
            (
                "GET",
                "/api/v1/repos/o/gone/issues/2".into(),
                404,
                json!({"message": "not found"}),
            ),
            ("GET", listing("gone"), 404, json!({"message": "not found"})),
            (
                "GET",
                "/api/v1/repos/o/down/issues/2".into(),
                404,
                json!({"message": "not found"}),
            ),
            (
                "GET",
                listing("down"),
                500,
                json!({"message": "unavailable"}),
            ),
        ]);
        let forge = ForgejoForge::new(&url, "token", "artidezi");
        let IssueLookup::Found(closed) = forge.get_issue("o/r", 1).unwrap() else {
            panic!("expected the issue");
        };
        assert_eq!(
            closed.state,
            IssueState::Closed {
                at: "2026-01-02T00:00:00Z".parse().unwrap()
            }
        );
        assert!(closed.has_label("artidezi-improvement"));
        assert_eq!(forge.get_issue("o/r", 2).unwrap(), IssueLookup::Gone);
        assert!(matches!(
            forge.get_issue("o/r", 3).unwrap(),
            IssueLookup::Inaccessible(_)
        ));
        // Without readable issues, a missing issue proves nothing.
        for repo in ["o/no-issues", "o/gone"] {
            assert!(
                matches!(
                    forge.get_issue(repo, 2).unwrap(),
                    IssueLookup::Inaccessible(_)
                ),
                "{repo}"
            );
        }
        assert!(forge.get_issue("o/down", 2).is_err());
    }

    #[test]
    fn issue_writes_are_refused_without_a_grant_before_any_request() {
        // Nothing listens: a request would fail as an outage, not as a refusal.
        let forge = ForgejoForge::new("http://127.0.0.1:1", "token", "artidezi")
            .with_issue_writes(["o/granted".to_owned()].into_iter().collect());
        let issue = NewIssue {
            title: "Debt".into(),
            body: "text".into(),
            label: "artidezi-improvement".into(),
        };
        for result in [
            forge.create_issue("o/r", &issue).map(|_| ()),
            forge.comment_on_issue("o/r", 1, "text").map(|_| ()),
            forge.close_issue("o/r", 1).map(|_| ()),
        ] {
            let error = result.unwrap_err();
            assert!(error.to_string().contains("not granted"), "{error}");
        }
        assert!(forge.issue_writes_allowed_for("O/Granted"));
        assert!(!forge.issue_writes_allowed_for("o/r"));
    }

    #[test]
    fn improvement_requests_end_by_their_deadline() {
        // Accepts connections and never answers.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let accepted = Arc::new(Mutex::new(0));
        let count = accepted.clone();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                *count.lock().unwrap() += 1;
                held.push(stream);
            }
        });
        let forge = ForgejoForge::new(&url, "token", "artidezi");
        let started = std::time::Instant::now();
        let deadline = crate::Deadline::at(started + std::time::Duration::from_millis(200));
        let client = forge.improvement_client(deadline).unwrap();
        assert!(matches!(
            client.list_open_issues_with_label("o/r", "artidezi-improvement"),
            Err(ForgeError::DeadlineExceeded)
        ));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        let sent = *accepted.lock().unwrap();
        assert_eq!(sent, 1);
        // Once it passed, nothing is sent.
        assert!(matches!(
            client.get_issue("o/r", 1),
            Err(ForgeError::DeadlineExceeded)
        ));
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(*accepted.lock().unwrap(), sent);
    }

    /// Loopback API that answers reads with `reply(path)` and stops its caller (`stopped`) while
    /// it answers the first one. Returns the URL, the stop flag and the requests it received.
    fn serve_stopping_reads(
        reply: fn(&str) -> Value,
    ) -> (String, Arc<AtomicBool>, Arc<Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let stopped = Arc::new(AtomicBool::new(false));
        let requested = Arc::new(Mutex::new(Vec::new()));
        let (stop, log) = (stopped.clone(), requested.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut parts = line.split_whitespace();
                let (method, path) = (parts.next().unwrap(), parts.next().unwrap().to_owned());
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                }
                log.lock().unwrap().push(format!("{method} {path}"));
                stop.store(true, Ordering::SeqCst);
                let body = reply(&path).to_string();
                write!(stream, "HTTP/1.1 200 X\r\nContent-Type: application/json\r\nX-Total-Count: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        (url, stopped, requested)
    }

    #[test]
    fn a_stop_during_a_writes_own_reads_sends_no_write() {
        let (url, stopped, requested) = serve_stopping_reads(|path| {
            if path.contains("/labels") {
                json!([{"id": 7, "name": "artidezi-improvement"}])
            } else {
                issue_record(4, "artidezi", "open", &["artidezi-improvement"])
            }
        });
        let forge = ForgejoForge::new(&url, "token", "artidezi")
            .with_issue_writes(["o/r".to_owned()].into_iter().collect());
        let stop = stopped.clone();
        let deadline =
            crate::Deadline::at(std::time::Instant::now() + std::time::Duration::from_secs(30))
                .with_stop(move || stop.load(Ordering::SeqCst));
        let client = forge.improvement_client(deadline).unwrap();
        let issue = NewIssue {
            title: "Debt".into(),
            body: "text".into(),
            label: "artidezi-improvement".into(),
        };
        // Stopped while the label is looked up: the issue is not created.
        assert!(matches!(
            client.create_issue("o/r", &issue),
            Err(ForgeError::Stopped)
        ));
        // Stopped while the issue's ownership is read: no comment or close follows.
        stopped.store(false, Ordering::SeqCst);
        assert!(matches!(
            client.comment_on_issue("o/r", 4, "text"),
            Err(ForgeError::Stopped)
        ));
        stopped.store(false, Ordering::SeqCst);
        assert!(matches!(
            client.close_issue("o/r", 4),
            Err(ForgeError::Stopped)
        ));
        let requested = requested.lock().unwrap();
        assert_eq!(requested.len(), 3, "{requested:?}");
        assert!(requested.iter().all(|request| request.starts_with("GET ")));
    }

    #[test]
    fn issue_writes_refuse_issues_artidezi_did_not_open() {
        let url = serve_routes(vec![(
            "GET",
            "/api/v1/repos/o/r/issues/4".into(),
            200,
            issue_record(4, "ann", "open", &["artidezi-improvement"]),
        )]);
        let forge = ForgejoForge::new(&url, "token", "artidezi")
            .with_issue_writes(["o/r".to_owned()].into_iter().collect());
        // The stub panics on any write, so a refusal must come before one.
        assert!(forge.comment_on_issue("o/r", 4, "text").is_err());
        assert!(forge.close_issue("o/r", 4).is_err());
    }
}
