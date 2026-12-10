// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
// SPDX-License-Identifier: Apache-2.0

//! GitHub App authentication, narrow read tokens and opt-in publication credentials.

use artidezi_contract::time::{SignedDuration, Timestamp};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use openssl::{
    hash::MessageDigest,
    pkey::{Id, PKey, Private},
    sign::Signer,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::http::Http;
use super::{
    GithubReader, PullRef, PullRequest, Repository, validate_pull_identity, validate_remote,
    validate_source,
};
use crate::{
    CheckResult, CheckResultKind, ChecksState, CiJobLog, Deadline, ExpectedProposal, ForgeAdapter,
    ForgeError, ImprovementClient as _, Issue, IssueComment, IssueLookup, IssueState,
    IssueWriteRepositories, LatestIssueComments, MergeMethod, MergeRequestInfo,
    MergeRequestListing, MergeRequestState, MergeRequestSummary, NewIssue, NewMergeRequest, Result,
    RetryCause, SourceActionsWithoutChecks, SourceMergeAuthors, source_checks_permit,
};
use artidezi_contract::common::CommitSha;
use artidezi_git::cache::HttpsCredentials;

pub(super) const LACKS_PERMISSIONS: &str =
    "GitHub installation lacks required repository permissions";
const READ_PERMISSIONS: [&str; 5] = [
    "metadata",
    "contents",
    "pull_requests",
    "checks",
    "statuses",
];

const SOURCE_PERMISSIONS: [&str; 2] = ["metadata", "contents"];

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GithubAppIdentity {
    pub client_id: String,
    pub installation_id: u64,
    pub account: String,
    pub bot_login: String,
}

#[derive(Deserialize)]
struct App {
    id: u64,
    client_id: String,
    slug: String,
}
#[derive(Deserialize)]
struct Account {
    login: String,
}
#[derive(Deserialize)]
struct Installation {
    id: u64,
    app_id: u64,
    account: Account,
    repository_selection: String,
    permissions: BTreeMap<String, String>,
    suspended_at: Option<String>,
}
#[derive(Deserialize)]
struct TokenRepository {
    full_name: String,
}
#[derive(Deserialize)]
struct TokenReply {
    token: String,
    expires_at: Timestamp,
    permissions: BTreeMap<String, String>,
    repositories: Vec<TokenRepository>,
}
struct Token {
    value: String,
    expires_at: Timestamp,
}

/// No arbitrary endpoints, personal credentials or write capability. Each token is restricted to
/// one configured repository and read permissions, even if the App installation has broader access.
pub struct GithubForge {
    identity: GithubAppIdentity,
    key: PKey<Private>,
    repositories: BTreeSet<String>,
    /// Lowercased `repositories` only fetched from, as app sources; tokens read their code alone.
    source_repositories: BTreeSet<String>,
    tokens: Mutex<BTreeMap<String, Token>>,
    actions_tokens: Mutex<BTreeMap<String, Token>>,
    observation_tokens: Mutex<BTreeMap<String, Token>>,
    publication_repositories: BTreeSet<String>,
    approval_repositories: BTreeSet<String>,
    /// Authors per repository whose pull requests a merge handler may merge.
    merge_authors: SourceMergeAuthors,
    /// Narrower still: authors whose pull requests may be approved or merged with no checks.
    without_checks: SourceActionsWithoutChecks,
    /// Lowercased repositories where ArtiDezi may merge its own adaptation pull requests.
    adaptation_merge_repositories: BTreeSet<String>,
    write_tokens: Mutex<BTreeMap<String, Token>>,
    workflow_write_tokens: Mutex<BTreeMap<String, Token>>,
    /// Repositories where ArtiDezi may write improvement issues.
    issue_repositories: IssueWriteRepositories,
    http: Arc<Http>,
    /// Every request of improvement issues and reporting, so that their rate limits and refusals
    /// never set the backoff that pull request work waits for. It still waits for that backoff.
    issue_http: Arc<Http>,
    /// The tokens of `issue_http`'s requests, of every scope, keyed by scope and repository and
    /// renewed through that lane, so that its renewals never wait for or hold up the others.
    lane_tokens: Mutex<BTreeMap<String, Token>>,
}

/// Which HTTP lane a request uses, with its backoff and tokens.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    Shared,
    /// Improvement issues and reporting; see `GithubForge::issue_http`.
    Improvements,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenScope {
    Read,
    /// Issues as well as pull requests, for attention observation only.
    Observation,
    ActionsRead,
    Publication,
    WorkflowPublication,
    /// Issues write and Metadata read only, for improvement issues.
    IssueWrite,
}

impl GithubForge {
    pub fn new(
        identity: GithubAppIdentity,
        pem: &str,
        repositories: BTreeSet<String>,
    ) -> Result<Self> {
        Self::at(identity, pem, repositories, "https://api.github.com")
    }

    #[cfg(any(test, feature = "test-fixtures"))]
    pub(super) fn at_for_fixture(
        identity: GithubAppIdentity,
        pem: &str,
        repositories: BTreeSet<String>,
        api: &str,
    ) -> Result<Self> {
        let port = api
            .strip_prefix("http://127.0.0.1:")
            .and_then(|p| p.parse::<u16>().ok());
        if port.is_none_or(|p| p == 0) {
            return Err(invalid("test API must be loopback"));
        }
        Self::at(identity, pem, repositories, api)
    }

    fn at(
        identity: GithubAppIdentity,
        pem: &str,
        repositories: BTreeSet<String>,
        api: &str,
    ) -> Result<Self> {
        if identity.installation_id == 0
            || identity.client_id.is_empty()
            || !identity
                .client_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            || identity.account.is_empty()
            || !identity
                .account
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            || !identity.bot_login.ends_with("[bot]")
            || repositories.is_empty()
        {
            return Err(invalid(
                "GitHub needs an App client ID, installation ID/account, bot login and explicit repositories",
            ));
        }
        let repositories: BTreeSet<_> =
            repositories.into_iter().map(|r| r.to_lowercase()).collect();
        for remote in &repositories {
            validate_remote(remote)?;
            if !remote
                .split_once('/')
                .is_some_and(|(account, _)| account.eq_ignore_ascii_case(&identity.account))
            {
                return Err(invalid(
                    "GitHub repository is outside the configured installation account",
                ));
            }
        }
        // Avoid OpenSSL's interactive decryption callback; service credentials must be unattended.
        if pem.contains("ENCRYPTED") {
            return Err(invalid(
                "GitHub App key must be an unencrypted RSA PEM file protected by filesystem permissions",
            ));
        }
        let http = Arc::new(Http::new(api));
        let key = PKey::private_key_from_pem(pem.as_bytes())
            .map_err(|_| invalid("GitHub App private key is not a valid RSA PEM"))?;
        if key.id() != Id::RSA || key.bits() < 2048 {
            return Err(invalid(
                "GitHub App requires an RSA key of at least 2048 bits",
            ));
        }
        Ok(Self {
            identity,
            key,
            repositories,
            source_repositories: BTreeSet::new(),
            tokens: Mutex::new(BTreeMap::new()),
            actions_tokens: Mutex::new(BTreeMap::new()),
            observation_tokens: Mutex::new(BTreeMap::new()),
            publication_repositories: BTreeSet::new(),
            approval_repositories: BTreeSet::new(),
            merge_authors: SourceMergeAuthors::default(),
            without_checks: SourceActionsWithoutChecks::default(),
            adaptation_merge_repositories: BTreeSet::new(),
            write_tokens: Mutex::new(BTreeMap::new()),
            workflow_write_tokens: Mutex::new(BTreeMap::new()),
            issue_repositories: IssueWriteRepositories::default(),
            issue_http: Arc::new(Http::lane(api, http.clone())),
            lane_tokens: Mutex::new(BTreeMap::new()),
            http,
        })
    }

    /// Configured repositories that ArtiDezi only fetches from. Their tokens ask for Metadata and
    /// Contents read only, and no other token is issued for them.
    pub fn with_source_repositories(mut self, repositories: BTreeSet<String>) -> Result<Self> {
        for remote in &repositories {
            self.remote(remote)?;
        }
        self.source_repositories = repositories.into_iter().map(|r| r.to_lowercase()).collect();
        Ok(self)
    }

    /// Explicit controller configuration, separate from the App installation's permissions.
    pub fn with_publication_repositories(mut self, repositories: BTreeSet<String>) -> Result<Self> {
        for remote in &repositories {
            self.remote(remote)?;
        }
        self.publication_repositories =
            repositories.into_iter().map(|r| r.to_lowercase()).collect();
        Ok(self)
    }

    /// Approval and merge authority are narrower than ordinary publication authority. Merges are
    /// limited to the authors merge handlers name per repository.
    pub fn with_source_actions(
        mut self,
        approvals: BTreeSet<String>,
        merges: SourceMergeAuthors,
    ) -> Result<Self> {
        for remote in approvals.iter().map(String::as_str).chain(merges.remotes()) {
            self.require_publication(remote)?;
        }
        self.approval_repositories = approvals.into_iter().map(|r| r.to_lowercase()).collect();
        self.merge_authors = merges;
        Ok(self)
    }

    /// Source approvals and merges that may proceed when GitHub reports no checks at all for the
    /// head. Each still needs the matching `with_source_actions` authority.
    pub fn with_source_actions_without_checks(
        mut self,
        actions: SourceActionsWithoutChecks,
    ) -> Result<Self> {
        for remote in actions.approvals.remotes().chain(actions.merges.remotes()) {
            self.require_publication(remote)?;
        }
        self.without_checks = actions;
        Ok(self)
    }

    /// Repositories where ArtiDezi may merge its own `artidezi/` adaptation pull requests once
    /// their checks pass. Without it, the adapter never merges a pull request it opened.
    pub fn with_adaptation_merges(mut self, repositories: BTreeSet<String>) -> Result<Self> {
        for remote in &repositories {
            self.require_publication(remote)?;
        }
        self.adaptation_merge_repositories =
            repositories.into_iter().map(|r| r.to_lowercase()).collect();
        Ok(self)
    }

    /// Repositories where ArtiDezi may open, comment on and close improvement issues, derived
    /// from configuration. Independent of publication: a read-only repository can receive issues,
    /// and its issue token never includes Contents or Pull requests write.
    pub fn with_issue_writes(mut self, repositories: IssueWriteRepositories) -> Result<Self> {
        for remote in repositories.remotes() {
            self.remote(remote)?;
        }
        self.issue_repositories = repositories;
        Ok(self)
    }

    fn require_publication(&self, remote: &str) -> Result<()> {
        self.remote(remote)?;
        if !self
            .publication_repositories
            .contains(&remote.to_lowercase())
        {
            return Err(read_only());
        }
        Ok(())
    }

    fn remote(&self, remote: &str) -> Result<()> {
        validate_remote(remote)?;
        if !self.repositories.contains(&remote.to_lowercase()) {
            return Err(invalid(
                "GitHub repository is outside this forge binding's configured scope",
            ));
        }
        Ok(())
    }

    fn jwt(&self) -> Result<String> {
        let now = Timestamp::now().unix_seconds();
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let claims = URL_SAFE_NO_PAD.encode(
            json!({"iss": self.identity.client_id, "iat": now - 60, "exp": now + 540}).to_string(),
        );
        let payload = format!("{header}.{claims}");
        let mut signer = Signer::new(MessageDigest::sha256(), &self.key)
            .map_err(|_| invalid("GitHub App JWT signer initialization failed"))?;
        signer
            .update(payload.as_bytes())
            .map_err(|_| invalid("GitHub App JWT signing failed"))?;
        let signature = signer
            .sign_to_vec()
            .map_err(|_| invalid("GitHub App JWT signing failed"))?;
        Ok(format!("{payload}.{}", URL_SAFE_NO_PAD.encode(signature)))
    }

    fn token(&self, remote: &str) -> Result<String> {
        self.scoped_token(remote, TokenScope::Read)
    }

    pub(super) fn actions_token(&self, remote: &str) -> Result<String> {
        self.scoped_token(remote, TokenScope::ActionsRead)
    }

    pub(super) fn http(&self) -> &Http {
        &self.http
    }

    fn scoped_token(&self, remote: &str, scope: TokenScope) -> Result<String> {
        let lane = if scope == TokenScope::IssueWrite {
            Lane::Improvements
        } else {
            Lane::Shared
        };
        self.scoped_token_on(remote, scope, lane, Deadline::NONE)
    }

    fn lane_http(&self, lane: Lane) -> &Arc<Http> {
        match lane {
            Lane::Shared => &self.http,
            Lane::Improvements => &self.issue_http,
        }
    }

    /// Forgets `remote`'s tokens of the improvements lane, of every scope.
    fn forget_lane_tokens(&self, remote: &str) {
        let suffix = format!(" {}", remote.to_lowercase());
        self.lane_tokens
            .lock()
            .unwrap()
            .retain(|key, _| !key.ends_with(&suffix));
    }

    /// A token of `scope` from `lane`'s cache, renewed through that lane.
    fn scoped_token_on(
        &self,
        remote: &str,
        scope: TokenScope,
        lane: Lane,
        deadline: Deadline,
    ) -> Result<String> {
        let http = self.lane_http(lane).as_ref();
        self.remote(remote)?;
        if matches!(
            scope,
            TokenScope::Publication | TokenScope::WorkflowPublication
        ) {
            self.require_publication(remote)?;
        }
        if scope == TokenScope::IssueWrite {
            self.issue_repositories.require(remote)?;
        }
        let remote = remote.to_lowercase();
        let source_only = self.source_repositories.contains(&remote);
        if source_only && scope != TokenScope::Read {
            return Err(read_only());
        }
        let (mut tokens, key) = match (lane, scope) {
            (Lane::Improvements, _) => (
                self.lane_tokens.lock().unwrap(),
                format!("{scope:?} {remote}"),
            ),
            (_, TokenScope::Read) => (self.tokens.lock().unwrap(), remote.clone()),
            (_, TokenScope::ActionsRead) => (self.actions_tokens.lock().unwrap(), remote.clone()),
            (_, TokenScope::Observation) => {
                (self.observation_tokens.lock().unwrap(), remote.clone())
            }
            (_, TokenScope::Publication) => (self.write_tokens.lock().unwrap(), remote.clone()),
            (_, TokenScope::WorkflowPublication) => {
                (self.workflow_write_tokens.lock().unwrap(), remote.clone())
            }
            (_, TokenScope::IssueWrite) => {
                return Err(invalid("issue write tokens are issued on their own lane"));
            }
        };
        if let Some(token) = tokens.get(&key)
            && token.expires_at > Timestamp::now() + SignedDuration::from_secs(120)
        {
            return Ok(token.value.clone());
        }
        // Recheck installation identity/permission changes whenever a repository token is renewed.
        let jwt = self.jwt()?;
        let (app, _): (App, _) = http.get_versioned("/app", Some(&jwt), false, deadline.clone())?;
        if app.client_id != self.identity.client_id
            || format!("{}[bot]", app.slug) != self.identity.bot_login
        {
            return Err(invalid(
                "GitHub App identity does not match client_id/bot_login",
            ));
        }
        let (installation, _): (Installation, _) = http.get_versioned(
            &format!("/app/installations/{}", self.identity.installation_id),
            Some(&jwt),
            false,
            deadline.clone(),
        )?;
        if installation.id != self.identity.installation_id
            || installation.app_id != app.id
            || !installation
                .account
                .login
                .eq_ignore_ascii_case(&self.identity.account)
            || installation.suspended_at.is_some()
            || !matches!(
                installation.repository_selection.as_str(),
                "selected" | "all"
            )
        {
            return Err(invalid(
                "GitHub installation identity/selection is invalid or the installation is suspended",
            ));
        }
        // Installation authority may be broader; each issued token must exactly match this operation.
        let mut permissions: BTreeMap<String, String> = if scope == TokenScope::ActionsRead {
            [
                ("metadata".into(), "read".into()),
                ("actions".into(), "read".into()),
            ]
            .into()
        } else if scope == TokenScope::Observation {
            [
                ("metadata".into(), "read".into()),
                ("issues".into(), "read".into()),
                ("pull_requests".into(), "read".into()),
            ]
            .into()
        } else if scope == TokenScope::IssueWrite {
            [
                ("metadata".into(), "read".into()),
                ("issues".into(), "write".into()),
            ]
            .into()
        } else if scope == TokenScope::WorkflowPublication {
            [
                ("metadata".into(), "read".into()),
                ("contents".into(), "write".into()),
                ("workflows".into(), "write".into()),
            ]
            .into()
        } else if source_only {
            SOURCE_PERMISSIONS
                .iter()
                .map(|p| (p.to_string(), "read".into()))
                .collect()
        } else {
            READ_PERMISSIONS
                .iter()
                .map(|p| (p.to_string(), "read".into()))
                .collect()
        };
        if scope == TokenScope::Publication {
            permissions.insert("contents".into(), "write".into());
            permissions.insert("pull_requests".into(), "write".into());
        }
        for (name, required) in &permissions {
            let actual = installation.permissions.get(name).map(String::as_str);
            if actual != Some(required.as_str()) && !(required == "read" && actual == Some("write"))
            {
                if scope == TokenScope::Observation {
                    return Err(ForgeError::Unsupported(
                        "the GitHub App installation lacks Issues: Read, which observation needs"
                            .into(),
                    ));
                }
                if scope == TokenScope::IssueWrite {
                    return Err(invalid(
                        "GitHub installation lacks Issues: Write, which improvement issues need",
                    ));
                }
                return Err(invalid(LACKS_PERMISSIONS));
            }
        }
        // Even an installation covering all repositories only receives credentials for this
        // explicitly configured repository. Installation scope never enrolls projects implicitly.
        let (_, name) = remote.split_once('/').expect("validated remote");
        let reply: TokenReply = http.installation_token(
            self.identity.installation_id,
            &jwt,
            &json!({"repositories": [name], "permissions": permissions}),
            deadline.clone(),
        )?;
        if reply.permissions != permissions {
            return Err(invalid(
                "GitHub token permissions differ from requested scope",
            ));
        }
        if reply.repositories.len() != 1
            || !reply.repositories[0]
                .full_name
                .eq_ignore_ascii_case(&remote)
            || reply.permissions.keys().any(|k| {
                !READ_PERMISSIONS.contains(&k.as_str())
                    && !(scope == TokenScope::ActionsRead && k == "actions")
                    && !(matches!(scope, TokenScope::Observation | TokenScope::IssueWrite)
                        && k == "issues")
                    && !(scope == TokenScope::WorkflowPublication && k == "workflows")
            })
            || reply.token.is_empty()
            || reply.token.chars().any(char::is_whitespace)
            || reply.expires_at <= Timestamp::now() + SignedDuration::from_secs(120)
            || reply.expires_at > Timestamp::now() + SignedDuration::from_secs(3900)
        {
            return Err(invalid(
                "GitHub installation token returned unexpected repository/permission scope or expiration",
            ));
        }
        http.clear_cache();
        let value = reply.token;
        tokens.insert(
            key,
            Token {
                value: value.clone(),
                expires_at: reply.expires_at,
            },
        );
        Ok(value)
    }

    fn read<T>(&self, remote: &str, f: impl FnOnce(&GithubReader) -> Result<T>) -> Result<T> {
        self.read_as(remote, TokenScope::Read, f)
    }

    fn read_as<T>(
        &self,
        remote: &str,
        scope: TokenScope,
        f: impl FnOnce(&GithubReader) -> Result<T>,
    ) -> Result<T> {
        self.read_on(remote, scope, Lane::Shared, Deadline::NONE, f)
    }

    /// A read of improvement issues, on their own lane.
    fn issue_read<T>(
        &self,
        remote: &str,
        deadline: Deadline,
        f: impl FnOnce(&GithubReader) -> Result<T>,
    ) -> Result<T> {
        self.read_on(
            remote,
            TokenScope::Observation,
            Lane::Improvements,
            deadline,
            f,
        )
    }

    fn read_on<T>(
        &self,
        remote: &str,
        scope: TokenScope,
        lane: Lane,
        deadline: Deadline,
        f: impl FnOnce(&GithubReader) -> Result<T>,
    ) -> Result<T> {
        let http = self.lane_http(lane);
        let reader = GithubReader {
            token: Some(self.scoped_token_on(remote, scope, lane, deadline.clone())?),
            http: http.clone(),
            conditional: true,
            deadline,
        };
        let result = (|| {
            let repository: Repository = reader.get(&format!("/repos/{remote}"))?;
            if !repository.full_name.eq_ignore_ascii_case(remote)
                || repository.archived
                || repository.disabled
            {
                return Err(invalid(
                    "GitHub repository identity changed or the repository is archived/disabled",
                ));
            }
            f(&reader)
        })();
        if matches!(result, Err(ForgeError::AuthenticationRejected)) {
            if lane == Lane::Improvements {
                self.forget_lane_tokens(remote);
            } else {
                self.tokens.lock().unwrap().remove(&remote.to_lowercase());
                self.observation_tokens
                    .lock()
                    .unwrap()
                    .remove(&remote.to_lowercase());
            }
            http.clear_cache();
        }
        result
    }

    fn mutate<T: serde::de::DeserializeOwned>(
        &self,
        remote: &str,
        method: &str,
        path: &str,
        body: &serde_json::Value,
        expected: u16,
    ) -> Result<T> {
        let token = self.scoped_token(remote, TokenScope::Publication)?;
        let result = self
            .http
            .mutate(method, path, &token, body, expected, Deadline::NONE);
        if matches!(result, Err(ForgeError::AuthenticationRejected)) {
            self.write_tokens
                .lock()
                .unwrap()
                .remove(&remote.to_lowercase());
            self.http.clear_cache();
        }
        result
    }

    /// An issue write with the issue-only token. Never retried, like every mutation.
    fn issue_mutate<T: serde::de::DeserializeOwned>(
        &self,
        remote: &str,
        method: &str,
        path: &str,
        body: &serde_json::Value,
        expected: u16,
        deadline: Deadline,
    ) -> Result<T> {
        let token = self.scoped_token_on(
            remote,
            TokenScope::IssueWrite,
            Lane::Improvements,
            deadline.clone(),
        )?;
        let result = self
            .issue_http
            .mutate(method, path, &token, body, expected, deadline);
        if matches!(result, Err(ForgeError::AuthenticationRejected)) {
            self.forget_lane_tokens(remote);
            self.issue_http.clear_cache();
        }
        result
    }

    /// Every page of an issue listing, without pull requests, refused as too large past the
    /// observation limit.
    fn issue_pages(&self, reader: &GithubReader, path: &str) -> Result<Vec<Issue>> {
        let records: Vec<IssueRecord> = stable_pages(
            reader,
            |page| format!("{path}&per_page=100&page={page}"),
            "issue",
        )?;
        let mut seen = BTreeSet::new();
        let mut issues = Vec::new();
        for record in records {
            if record.number == 0 {
                return Err(invalid("GitHub issue listing has an invalid number"));
            }
            if record.pull_request.is_none() && seen.insert(record.number) {
                issues.push(record.into_issue()?);
            }
        }
        Ok(issues)
    }

    /// Improvement reporting's view of the adapter; see [`ImprovementLane`].
    fn lane(&self, deadline: Deadline) -> ImprovementLane<'_> {
        ImprovementLane {
            forge: self,
            deadline,
        }
    }

    /// Live preflight: verify auth and selected repositories without scheduling a task or publishing.
    /// Installation-token issuance is the only POST performed.
    pub fn verify_installation(&self) -> Result<Vec<String>> {
        for remote in &self.repositories {
            self.read(remote, |_| Ok(()))?;
            if self.publication_repositories.contains(remote) {
                self.scoped_token(remote, TokenScope::Publication)?;
            }
            if self.issue_repositories.permits(remote) {
                self.scoped_token(remote, TokenScope::IssueWrite)?;
            }
        }
        Ok(self.repositories.iter().cloned().collect())
    }

    /// A pull request, and the checks of an open one when `with_checks`; without them, its checks
    /// are reported as pending with no results.
    fn pull(
        &self,
        reader: &GithubReader,
        remote: &str,
        number: u64,
        with_checks: bool,
    ) -> Result<MergeRequestInfo> {
        if number == 0 {
            return Err(invalid("pull request number must be positive"));
        }
        let path = format!("/repos/{remote}/pulls/{number}");
        let source: PullRequest = reader.get(&path)?;
        validate_source(&source, remote, number)?;
        if !with_checks {
            return pull_info(source, remote, number, ChecksState::Pending, None);
        }
        let (checks, check_results) = if source.state == "open" && !source.merged {
            let (statuses, check_runs, summary) =
                reader.checks(remote, &source.head.sha, |runs| {
                    super::workflow_events::out_of_band_suites(self, remote, &source.head.sha, runs)
                })?;
            let checks = match summary {
                "absent" => ChecksState::Absent,
                "inconclusive" => ChecksState::Inconclusive,
                "success" => ChecksState::Success,
                "failure" => ChecksState::Failure,
                _ => ChecksState::Pending,
            };
            let mut results = Vec::with_capacity(statuses.len() + check_runs.len());
            results.extend(statuses.into_iter().map(|status| CheckResult {
                kind: CheckResultKind::CommitStatus,
                name: status.context,
                status: status.state,
                conclusion: None,
            }));
            results.extend(check_runs.into_iter().map(|run| CheckResult {
                kind: CheckResultKind::CheckRun,
                name: run.name,
                status: run.status,
                conclusion: run.conclusion,
            }));
            (checks, Some(results))
        } else {
            (ChecksState::Pending, Some(Vec::new()))
        };
        let current: PullRequest = reader.get(&path)?;
        validate_source(&current, remote, number)?;
        if current.head.sha != source.head.sha
            || current.base.sha != source.base.sha
            || current.base.name != source.base.name
            || current.state != source.state
            || current.merged != source.merged
            || current.draft != source.draft
            || current.user.login != source.user.login
            || current.title != source.title
            || current.body != source.body
        {
            return Err(ForgeError::Temporary(
                "GitHub source changed while reading checks; retry".into(),
            ));
        }
        pull_info(source, remote, number, checks, check_results)
    }

    fn list_reviews_on(
        &self,
        lane: Lane,
        deadline: Deadline,
        remote: &str,
        number: u64,
    ) -> Result<Vec<crate::MergeRequestReview>> {
        self.read_on(remote, TokenScope::Read, lane, deadline, |reader| {
            let mut result = vec![];
            let mut seen = BTreeSet::new();
            for page in 1..=super::MAX_PAGES {
                let reviews: Vec<ReviewResponse> = reader.get(&format!(
                    "/repos/{remote}/pulls/{number}/reviews?per_page=100&page={page}"
                ))?;
                let count = reviews.len();
                for review in reviews {
                    if review.id == 0 || !seen.insert(review.id) {
                        return Err(invalid("inconsistent GitHub review listing"));
                    }
                    if review.state != "PENDING" {
                        result.push(review.into_review()?);
                    }
                }
                if count < 100 {
                    return Ok(result);
                }
            }
            Err(invalid("GitHub reviews exceed 1000 entries"))
        })
    }

    /// Every proposal from `branch`, in any state; with their checks when `with_checks`.
    fn proposals_for_branch_on(
        &self,
        lane: Lane,
        deadline: Deadline,
        remote: &str,
        branch: &str,
        with_checks: bool,
    ) -> Result<Vec<MergeRequestInfo>> {
        self.read_on(remote, TokenScope::Read, lane, deadline, |reader| {
            let owner = remote.split_once('/').unwrap().0;
            let head: String = format!("{owner}:{branch}")
                .bytes()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || b"-_.~".contains(&c) {
                        (c as char).to_string()
                    } else {
                        format!("%{c:02X}")
                    }
                })
                .collect();
            let mut result = vec![];
            let mut seen = BTreeSet::new();
            for page in 1..=super::MAX_PAGES {
                #[derive(Deserialize)]
                struct Listed {
                    number: u64,
                }
                let values: Vec<Listed> = reader.get(&format!(
                    "/repos/{remote}/pulls?state=all&head={head}&per_page=100&page={page}"
                ))?;
                let count = values.len();
                for value in values {
                    if value.number == 0 || !seen.insert(value.number) {
                        return Err(invalid("inconsistent GitHub proposal listing"));
                    }
                    let pull = self.pull(reader, remote, value.number, with_checks)?;
                    if pull.source_branch != branch {
                        return Err(invalid("GitHub proposal filter returned another branch"));
                    }
                    result.push(pull);
                }
                if count < 100 {
                    return Ok(result);
                }
            }
            Err(invalid("GitHub proposal listing exceeds 1000 entries"))
        })
    }
}

fn pull_info(
    source: PullRequest,
    remote: &str,
    number: u64,
    checks: ChecksState,
    check_results: Option<Vec<CheckResult>>,
) -> Result<MergeRequestInfo> {
    let state = match (source.merged, source.state.as_str()) {
        (true, _) => MergeRequestState::Merged,
        (false, "open") => MergeRequestState::Open,
        (false, "closed") => MergeRequestState::Closed,
        _ => return Err(invalid("GitHub returned an unknown source state")),
    };
    Ok(MergeRequestInfo {
        number,
        url: format!("https://github.com/{remote}/pull/{number}"),
        title: source.title,
        body: source.body.unwrap_or_default(),
        author_login: source.user.login,
        source_branch: source.head.name,
        target_branch: source.base.name,
        head_commit: CommitSha(source.head.sha),
        merge_commit: source.merge_commit_sha.map(CommitSha),
        state,
        draft: source.draft,
        checks,
        check_results,
    })
}

/// Improvement reporting's view of the adapter: every request, token renewals included, uses the
/// improvements lane, so a rate limit or refusal there never sets the backoff that approvals,
/// merges and other pull request work wait for. Pull requests are read without their checks.
struct ImprovementLane<'a> {
    forge: &'a GithubForge,
    /// Every request, token renewals included, starts before it and ends by it.
    deadline: Deadline,
}

impl ImprovementLane<'_> {
    /// ArtiDezi's own issue, for a write to it.
    fn own_issue(&self, remote: &str, number: u64) -> Result<Issue> {
        match self.get_issue(remote, number)? {
            IssueLookup::Found(issue) => {
                crate::require_own_issue(&issue, &self.forge.identity.bot_login)?;
                Ok(issue)
            }
            IssueLookup::Gone => Err(ForgeError::NotFound {
                entity: "issue",
                id: number.to_string(),
            }),
            IssueLookup::Inaccessible(reason) => Err(invalid(&format!(
                "issue #{number} is inaccessible: {reason}"
            ))),
        }
    }
}

impl crate::ImprovementClient for ImprovementLane<'_> {
    fn get_merge_request(&self, remote: &str, number: u64) -> Result<MergeRequestInfo> {
        self.forge.read_on(
            remote,
            TokenScope::Read,
            Lane::Improvements,
            self.deadline.clone(),
            |reader| self.forge.pull(reader, remote, number, false),
        )
    }
    fn list_reviews(&self, remote: &str, number: u64) -> Result<Vec<crate::MergeRequestReview>> {
        self.forge
            .list_reviews_on(Lane::Improvements, self.deadline.clone(), remote, number)
    }
    fn proposals_for_branch(&self, remote: &str, branch: &str) -> Result<Vec<MergeRequestInfo>> {
        self.forge.proposals_for_branch_on(
            Lane::Improvements,
            self.deadline.clone(),
            remote,
            branch,
            false,
        )
    }
    fn list_open_issues_with_label(&self, remote: &str, label: &str) -> Result<Vec<Issue>> {
        // Oldest first: an issue opened during pagination is appended, so none is skipped.
        let path = format!(
            "/repos/{remote}/issues?state=open&labels={}&sort=created&direction=asc",
            crate::encode_component(label)
        );
        self.forge
            .issue_read(remote, self.deadline.clone(), |reader| {
                Ok(self
                    .forge
                    .issue_pages(reader, &path)?
                    .into_iter()
                    .filter(|issue| issue.state == IssueState::Open && issue.has_label(label))
                    .collect())
            })
    }
    fn list_closed_issues_with_label(
        &self,
        remote: &str,
        label: &str,
        since: Timestamp,
    ) -> Result<Vec<Issue>> {
        // `since` compares the update time, which a close moves to the closing time or later.
        // Oldest first, as above.
        let path = format!(
            "/repos/{remote}/issues?state=closed&labels={}&since={}&sort=created&direction=asc",
            crate::encode_component(label),
            crate::query_day(since)
        );
        self.forge
            .issue_read(remote, self.deadline.clone(), |reader| {
                Ok(self
                    .forge
                    .issue_pages(reader, &path)?
                    .into_iter()
                    .filter(|issue| {
                        issue.closed_at().is_some_and(|at| at >= since) && issue.has_label(label)
                    })
                    .collect())
            })
    }
    fn get_issue(&self, remote: &str, number: u64) -> Result<IssueLookup> {
        if number == 0 {
            return Err(invalid("issue number must be positive"));
        }
        self.forge.issue_read(remote, self.deadline.clone(), |reader| {
            let not_found =
                match reader.get::<IssueRecord>(&format!("/repos/{remote}/issues/{number}")) {
                    Ok(record) if record.number == number => {
                        return Ok(IssueLookup::Found(record.into_issue()?));
                    }
                    Ok(_) => return Err(invalid("GitHub returned another issue")),
                    Err(error) if not_found_or_moved(&error) => error,
                    Err(ForgeError::RetryAfter {
                        cause: RetryCause::Refused,
                        ..
                    }) => return Ok(IssueLookup::Inaccessible("GitHub refused the read".into())),
                    Err(error) => return Err(error),
                };
            // 404 for a missing issue, 410 for a deleted one and a redirect for one moved to
            // another repository; but GitHub also answers 410 when the repository's issues are
            // disabled, and 404 when they are not readable. Only a successful issue listing of
            // the same repository tells that this issue itself is gone.
            match reader.get::<Vec<serde_json::Value>>(&format!(
                "/repos/{remote}/issues?state=all&per_page=1&page=1"
            )) {
                Ok(_) => Ok(IssueLookup::Gone),
                Err(error)
                    if not_found_or_moved(&error)
                        || matches!(
                            error,
                            ForgeError::RetryAfter {
                                cause: RetryCause::Refused,
                                ..
                            }
                        ) =>
                {
                    Ok(IssueLookup::Inaccessible(format!(
                        "the issue read answered {not_found} and the repository's issue listing \
                         {error}, so its issues are not readable"
                    )))
                }
                Err(error) => Err(error),
            }
        })
    }
    fn find_own_issues_with_marker(
        &self,
        remote: &str,
        marker: &str,
        since: Timestamp,
    ) -> Result<Vec<Issue>> {
        // `since` compares the update time, which is never before the creation time.
        let path = format!(
            "/repos/{remote}/issues?state=all&since={}&sort=created&direction=asc",
            crate::query_time(since)
        );
        self.forge
            .issue_read(remote, self.deadline.clone(), |reader| {
                Ok(self
                    .forge
                    .issue_pages(reader, &path)?
                    .into_iter()
                    .filter(|issue| {
                        issue.author.login == self.forge.identity.bot_login
                            && issue.body.contains(marker)
                    })
                    .collect())
            })
    }
    fn list_issue_comments(
        &self,
        remote: &str,
        number: u64,
        since: Option<Timestamp>,
    ) -> Result<Vec<IssueComment>> {
        let query = since
            .map(|since| format!("since={}&", crate::query_time(since)))
            .unwrap_or_default();
        self.forge.issue_read(remote, self.deadline.clone(), |reader| {
            let batch: Vec<IssueCommentRecord> = stable_pages(
                reader,
                |page| {
                    format!(
                        "/repos/{remote}/issues/{number}/comments?{query}per_page=100&page={page}"
                    )
                },
                "comment",
            )?;
            let mut seen = BTreeSet::new();
            Ok(batch
                .into_iter()
                .filter(|comment| comment.id != 0 && seen.insert(comment.id))
                .map(|comment| comment.into_comment(number))
                .collect())
        })
    }
    fn latest_issue_comments(
        &self,
        remote: &str,
        number: u64,
        limit: usize,
    ) -> Result<LatestIssueComments> {
        if limit == 0 || limit > 100 {
            return Err(invalid("latest issue comments: limit must be 1 to 100"));
        }
        self.forge
            .issue_read(remote, self.deadline.clone(), |reader| {
                // GitHub lists an issue's comments oldest first and in no other order, so the issue's
                // comment count tells which pages hold the latest: the last one, and the one before
                // when the last is not full. A comment added meanwhile may be missed; the result is
                // the latest as of the count.
                let issue: IssueRecord = reader.get(&format!("/repos/{remote}/issues/{number}"))?;
                if issue.number != number || issue.pull_request.is_some() {
                    return Err(invalid("GitHub returned another issue"));
                }
                let size = limit as u64;
                let last = issue.comments.div_ceil(size).max(1);
                let page = |page: u64| {
                    reader.get::<Vec<IssueCommentRecord>>(&format!(
                        "/repos/{remote}/issues/{number}/comments?per_page={limit}&page={page}"
                    ))
                };
                let mut records = page(last)?;
                if records.len() < limit && last > 1 {
                    let mut earlier = page(last - 1)?;
                    earlier.append(&mut records);
                    records = earlier;
                }
                let mut seen = BTreeSet::new();
                let mut comments: Vec<IssueComment> = records
                    .into_iter()
                    .filter(|comment| comment.id != 0 && seen.insert(comment.id))
                    .map(|comment| comment.into_comment(number))
                    .collect();
                comments.sort_by_key(|comment| (comment.created_at, comment.id));
                let total = issue.comments.max(comments.len() as u64);
                comments.drain(..comments.len().saturating_sub(limit));
                Ok(LatestIssueComments { comments, total })
            })
    }
    fn create_issue(&self, remote: &str, issue: &NewIssue) -> Result<Issue> {
        self.forge.remote(remote)?;
        self.forge.issue_repositories.require(remote)?;
        // GitHub creates a missing label along with the issue.
        let record: IssueRecord = self.forge.issue_mutate(
            remote,
            "POST",
            &format!("/repos/{remote}/issues"),
            &json!({"title": issue.title, "body": issue.body, "labels": [issue.label]}),
            201,
            self.deadline.clone(),
        )?;
        let created = record.into_issue()?;
        // GitHub silently drops labels a token may not set, so the receipt is checked.
        if created.author.login != self.forge.identity.bot_login
            || created.title != issue.title
            || created.state != IssueState::Open
            || !created.has_label(&issue.label)
        {
            return Err(invalid(
                "GitHub issue receipt differs from the requested issue",
            ));
        }
        Ok(created)
    }
    fn comment_on_issue(&self, remote: &str, number: u64, body: &str) -> Result<IssueComment> {
        self.forge.remote(remote)?;
        self.forge.issue_repositories.require(remote)?;
        self.own_issue(remote, number)?;
        let record: IssueCommentRecord = self.forge.issue_mutate(
            remote,
            "POST",
            &format!("/repos/{remote}/issues/{number}/comments"),
            &json!({ "body": body }),
            201,
            self.deadline.clone(),
        )?;
        let comment = record.into_comment(number);
        if comment.id == 0 || comment.author.login != self.forge.identity.bot_login {
            return Err(invalid(
                "GitHub comment receipt differs from the requested comment",
            ));
        }
        Ok(comment)
    }
    fn close_issue(&self, remote: &str, number: u64) -> Result<Issue> {
        self.forge.remote(remote)?;
        self.forge.issue_repositories.require(remote)?;
        let current = self.own_issue(remote, number)?;
        if current.state != IssueState::Open {
            return Ok(current);
        }
        let record: IssueRecord = self.forge.issue_mutate(
            remote,
            "PATCH",
            &format!("/repos/{remote}/issues/{number}"),
            &json!({"state": "closed"}),
            200,
            self.deadline.clone(),
        )?;
        let closed = record.into_issue()?;
        if closed.number != number || !matches!(closed.state, IssueState::Closed { .. }) {
            return Err(invalid("GitHub did not confirm closing the issue"));
        }
        Ok(closed)
    }
}

impl ForgeAdapter for GithubForge {
    fn protected_paths(&self) -> &'static [&'static str] {
        &[".github/workflows"]
    }
    fn ci_job_logs(&self, remote: &str, head: &CommitSha, names: &[String]) -> Vec<CiJobLog> {
        super::ci_logs::collect(self, remote, head, names)
    }
    fn writes_allowed(&self) -> bool {
        !self.publication_repositories.is_empty()
    }
    fn writes_allowed_for(&self, remote: &str) -> bool {
        self.publication_repositories
            .contains(&remote.to_lowercase())
    }
    fn git_push_credentials(&self, remote: &str) -> Result<Option<HttpsCredentials>> {
        Ok(Some(HttpsCredentials {
            username: "x-access-token".into(),
            token: self.scoped_token(remote, TokenScope::Publication)?,
        }))
    }
    fn git_push_workflow_credentials(&self, remote: &str) -> Result<Option<HttpsCredentials>> {
        Ok(Some(HttpsCredentials {
            username: "x-access-token".into(),
            token: self.scoped_token(remote, TokenScope::WorkflowPublication)?,
        }))
    }
    fn retry_after(&self) -> Option<Timestamp> {
        self.http.retry_after()
    }
    fn issue_retry_after(&self) -> Option<Timestamp> {
        self.issue_http.retry_after()
    }
    fn improvement_client(
        &self,
        deadline: Deadline,
    ) -> Option<Box<dyn crate::ImprovementClient + '_>> {
        Some(Box::new(self.lane(deadline)))
    }
    fn clone_url(&self, remote: &str) -> String {
        format!("https://github.com/{remote}.git")
    }
    fn git_credentials(&self, remote: &str) -> Result<Option<HttpsCredentials>> {
        Ok(Some(HttpsCredentials {
            username: "x-access-token".into(),
            token: self.token(remote)?,
        }))
    }
    fn branch_head(&self, remote: &str, branch: &str) -> Result<CommitSha> {
        if !git2::Reference::is_valid_name(&format!("refs/heads/{branch}")) {
            return Err(invalid("invalid GitHub target branch"));
        }
        self.read(remote, |reader| {
            #[derive(Deserialize)]
            struct Commit {
                sha: String,
            }
            #[derive(Deserialize)]
            struct Branch {
                name: String,
                commit: Commit,
            }
            let encoded: String = branch
                .bytes()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || b"-_.~".contains(&c) {
                        (c as char).to_string()
                    } else {
                        format!("%{c:02X}")
                    }
                })
                .collect();
            let value: Branch = reader.get(&format!("/repos/{remote}/branches/{encoded}"))?;
            let sha = CommitSha(value.commit.sha);
            if value.name != branch || !sha.is_well_formed() {
                return Err(invalid("GitHub branch identity is invalid"));
            }
            Ok(sha)
        })
    }
    fn merge_request_ref(&self, remote: &str, number: u64) -> Result<String> {
        self.remote(remote)?;
        if number == 0 {
            return Err(invalid("pull request number must be positive"));
        }
        Ok(format!("refs/pull/{number}/head"))
    }
    fn get_merge_request(&self, remote: &str, number: u64) -> Result<MergeRequestInfo> {
        self.read(remote, |reader| self.pull(reader, remote, number, true))
    }
    fn observation_support(&self) -> crate::ObservationSupport {
        crate::ObservationSupport {
            threads: true,
            conditional_requests: true,
        }
    }
    fn list_threads(
        &self,
        remote: &str,
        since: Option<Timestamp>,
    ) -> Result<Vec<crate::ObservedThread>> {
        // Newest first by creation (the default order): an issue updated during pagination keeps
        // its place, so the pages cannot skip it. An unchanged listing is answered with 304.
        let query = match since {
            Some(since) => format!("state=all&since={}", crate::query_time(since)),
            None => "state=open".to_owned(),
        };
        self.read_as(remote, TokenScope::Observation, |reader| {
            let mut seen = BTreeSet::new();
            let mut threads = Vec::new();
            for page in 1..=super::MAX_OBSERVATION_PAGES {
                let issues: Vec<super::Issue> = reader.get(&format!(
                    "/repos/{remote}/issues?{query}&per_page=100&page={page}"
                ))?;
                let count = issues.len();
                for issue in issues {
                    if issue.number == 0 {
                        return Err(invalid("GitHub issue listing has an invalid number"));
                    }
                    if seen.insert(issue.number) {
                        threads.push(issue.into_thread());
                    }
                }
                if count < 100 {
                    return Ok(threads);
                }
            }
            Err(ForgeError::TooLarge(format!(
                "GitHub issue listing has more than {} entries; too large to observe in one pass",
                super::MAX_OBSERVATION_PAGES * 100
            )))
        })
    }
    fn list_comments_since(
        &self,
        remote: &str,
        since: Timestamp,
    ) -> Result<Vec<crate::ObservedComment>> {
        // Oldest first by ID: new comments are appended, so the pages cannot skip one.
        let path = format!(
            "/repos/{remote}/issues/comments?since={}",
            crate::query_time(since)
        );
        self.read_as(remote, TokenScope::Observation, |reader| {
            super::all_comments(reader, &path, None)
        })
    }
    fn list_thread_comments(
        &self,
        remote: &str,
        number: u64,
    ) -> Result<Vec<crate::ObservedComment>> {
        let path = format!("/repos/{remote}/issues/{number}/comments");
        self.read_as(remote, TokenScope::Observation, |reader| {
            super::all_comments(reader, &path, Some(number))
        })
    }
    fn pull_request_target(&self, remote: &str, number: u64) -> Result<String> {
        if number == 0 {
            return Err(invalid("pull request number must be positive"));
        }
        #[derive(Deserialize)]
        struct Target {
            number: u64,
            head: PullRef,
            base: PullRef,
        }
        // One read of the pull request with the observation token: its checks do not matter.
        self.read_as(remote, TokenScope::Observation, |reader| {
            let pull: Target = reader.get(&format!("/repos/{remote}/pulls/{number}"))?;
            validate_pull_identity(pull.number, &pull.head, &pull.base, remote, number)?;
            Ok(pull.base.name)
        })
    }
    fn list_open_merge_request_summaries(
        &self,
        remote: &str,
        author: Option<&str>,
    ) -> Result<Vec<MergeRequestListing>> {
        // The token is bound to this configured repository. A full get_merge_request
        // validates repository state and the PR again before discovery prepares work.
        let reader = GithubReader {
            token: Some(self.token(remote)?),
            http: self.http.clone(),
            conditional: true,
            deadline: Deadline::NONE,
        };
        let result = (|| {
            #[derive(Deserialize)]
            struct Listed {
                number: u64,
                title: String,
                user: super::Author,
                state: String,
                draft: bool,
                head: PullRef,
                base: PullRef,
            }
            let mut seen = BTreeSet::new();
            let mut summaries = Vec::new();
            for page in 1..=super::MAX_PAGES {
                let items: Vec<Listed> = reader.get(&format!(
                    "/repos/{remote}/pulls?state=open&sort=created&direction=asc&per_page=100&page={page}"
                ))?;
                let count = items.len();
                for item in items {
                    if item.number == 0 || !seen.insert(item.number) || item.state != "open" {
                        return Err(invalid(
                            "GitHub open-source listing changed during pagination",
                        ));
                    }
                    validate_pull_identity(
                        item.number,
                        &item.head,
                        &item.base,
                        remote,
                        item.number,
                    )?;
                    if author.is_none_or(|a| a.eq_ignore_ascii_case(&item.user.login)) {
                        summaries.push(MergeRequestListing {
                            summary: MergeRequestSummary {
                                number: item.number,
                                title: item.title,
                                author_login: item.user.login,
                                source_branch: item.head.name,
                                target_branch: item.base.name,
                                head_commit: CommitSha(item.head.sha),
                                draft: item.draft,
                            },
                            details: None,
                        });
                    }
                }
                if count < 100 {
                    return Ok(summaries);
                }
            }
            Err(invalid(
                "GitHub open-source listing exceeds 1000 entries; narrow enrollment",
            ))
        })();
        if matches!(result, Err(ForgeError::AuthenticationRejected)) {
            self.tokens.lock().unwrap().remove(&remote.to_lowercase());
            self.http.clear_cache();
        }
        result
    }
    fn list_open_merge_requests(
        &self,
        remote: &str,
        author: Option<&str>,
    ) -> Result<Vec<MergeRequestInfo>> {
        self.read(remote, |reader| {
            #[derive(Deserialize)] struct Listed { number: u64, user: super::Author }
            let mut seen = BTreeSet::new();
            let mut numbers = Vec::new();
            for page in 1..=super::MAX_PAGES {
                let items: Vec<Listed> = reader.get(&format!("/repos/{remote}/pulls?state=open&sort=created&direction=asc&per_page=100&page={page}"))?;
                let count = items.len();
                for item in items {
                    if item.number == 0 || !seen.insert(item.number) { return Err(invalid("GitHub source listing changed during pagination")); }
                    if author.is_none_or(|a| a.eq_ignore_ascii_case(&item.user.login)) { numbers.push(item.number); }
                }
                if count < 100 { break; }
                if page == super::MAX_PAGES { return Err(invalid("GitHub open-source listing exceeds 1000 entries; narrow enrollment")); }
            }
            numbers.into_iter().map(|n| self.pull(reader, remote, n, true)).collect()
        })
    }
    fn proposals_for_branch(&self, remote: &str, branch: &str) -> Result<Vec<MergeRequestInfo>> {
        self.proposals_for_branch_on(Lane::Shared, Deadline::NONE, remote, branch, true)
    }
    fn create_merge_request(
        &self,
        remote: &str,
        request: &NewMergeRequest,
    ) -> Result<MergeRequestInfo> {
        self.require_publication(remote)?;
        if !request.source_branch.starts_with("artidezi/")
            || !git2::Reference::is_valid_name(&format!("refs/heads/{}", request.source_branch))
        {
            return Err(invalid("GitHub proposals require an ArtiDezi-owned branch"));
        }
        let response: PullRequest = self.mutate(remote, "POST", &format!("/repos/{remote}/pulls"),
            &json!({"title":request.title,"body":request.body,"head":request.source_branch,"base":request.target_branch,"draft":request.draft}), 201)?;
        validate_source(&response, remote, response.number)?;
        if response.user.login != self.identity.bot_login
            || response.head.name != request.source_branch
            || response.base.name != request.target_branch
        {
            return Err(invalid(
                "GitHub returned a proposal with unexpected ownership",
            ));
        }
        self.get_merge_request(remote, response.number)
    }
    fn update_merge_request(
        &self,
        remote: &str,
        number: u64,
        title: &str,
        body: &str,
    ) -> Result<()> {
        self.require_publication(remote)?;
        let current = self.get_merge_request(remote, number)?;
        if current.author_login != self.identity.bot_login
            || !current.source_branch.starts_with("artidezi/")
            || current.state != MergeRequestState::Open
        {
            return Err(invalid("cannot update a foreign or closed GitHub proposal"));
        }
        let _: serde_json::Value = self.mutate(
            remote,
            "PATCH",
            &format!("/repos/{remote}/pulls/{number}"),
            &json!({"title":title,"body":body}),
            200,
        )?;
        Ok(())
    }
    fn close_merge_request(
        &self,
        remote: &str,
        expected: &ExpectedProposal<'_>,
        comment: &str,
    ) -> Result<()> {
        self.require_publication(remote)?;
        let number = expected.number;
        // GitHub has no conditional close, so the proposal is rechecked right before each write.
        let require_expected = || {
            let current = self.get_merge_request(remote, number)?;
            if expected.matches(&current, &self.identity.bot_login) {
                Ok(())
            } else {
                Err(invalid(
                    "GitHub proposal is foreign, closed or changed; refusing to close it",
                ))
            }
        };
        require_expected()?;
        let _: serde_json::Value = self.mutate(
            remote,
            "POST",
            &format!("/repos/{remote}/issues/{number}/comments"),
            &json!({ "body": comment }),
            201,
        )?;
        require_expected()?;
        let response: PullRequest = self.mutate(
            remote,
            "PATCH",
            &format!("/repos/{remote}/pulls/{number}"),
            &json!({"state":"closed"}),
            200,
        )?;
        if response.number == number
            && !response.merged
            && response.head.sha != expected.head.as_str()
        {
            // A push landed after the last check, so the close hit a newer head that is not ours to close.
            let reopened = self
                .mutate::<PullRequest>(
                    remote,
                    "PATCH",
                    &format!("/repos/{remote}/pulls/{number}"),
                    &json!({"state":"open"}),
                    200,
                )
                .is_ok_and(|pull| pull.state == "open")
                && self
                    .get_merge_request(remote, number)
                    .is_ok_and(|pull| pull.state == MergeRequestState::Open);
            return Err(invalid(if reopened {
                "GitHub proposal moved while it was being closed; reopened it for human review"
            } else {
                "GitHub proposal moved while it was being closed and could not be reopened; reopen it by hand"
            }));
        }
        if response.number != number || response.state != "closed" || response.merged {
            return Err(invalid(
                "GitHub did not confirm closing the expected proposal",
            ));
        }
        Ok(())
    }
    fn list_reviews(&self, remote: &str, number: u64) -> Result<Vec<crate::MergeRequestReview>> {
        self.list_reviews_on(Lane::Shared, Deadline::NONE, remote, number)
    }
    fn create_comment_review(
        &self,
        remote: &str,
        number: u64,
        head: &CommitSha,
        body: &str,
    ) -> Result<crate::MergeRequestReview> {
        self.require_publication(remote)?;
        let current = self.get_merge_request(remote, number)?;
        if current.head_commit != *head || current.state != MergeRequestState::Open || current.draft
        {
            return Err(invalid("source changed before review"));
        }
        let response: ReviewResponse = self.mutate(
            remote,
            "POST",
            &format!("/repos/{remote}/pulls/{number}/reviews"),
            &json!({"event":"COMMENT","commit_id":head,"body":body}),
            200,
        )?;
        if response.author.login != self.identity.bot_login
            || response.state != "COMMENTED"
            || response.commit_id != head.as_str()
            || response.body != body
        {
            return Err(invalid(
                "GitHub review receipt differs from requested comment",
            ));
        }
        response.into_review()
    }
    fn create_approval_review(
        &self,
        remote: &str,
        number: u64,
        head: &CommitSha,
        body: &str,
    ) -> Result<crate::MergeRequestReview> {
        self.require_publication(remote)?;
        if !self.approval_repositories.contains(&remote.to_lowercase()) {
            return Err(read_only());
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
            || current.author_login == self.identity.bot_login
        {
            return Err(invalid("source changed or is not eligible for approval"));
        }
        let response: ReviewResponse = self.mutate(
            remote,
            "POST",
            &format!("/repos/{remote}/pulls/{number}/reviews"),
            &json!({"event":"APPROVE","commit_id":head,"body":body}),
            200,
        )?;
        if response.author.login != self.identity.bot_login
            || response.state != "APPROVED"
            || response.commit_id != head.as_str()
            || response.body != body
        {
            return Err(invalid(
                "GitHub approval receipt differs from requested review",
            ));
        }
        response.into_review()
    }
    fn merge(
        &self,
        remote: &str,
        number: u64,
        expected_head: &CommitSha,
        method: MergeMethod,
    ) -> Result<CommitSha> {
        self.require_publication(remote)?;
        let adaptations = self
            .adaptation_merge_repositories
            .contains(&remote.to_lowercase());
        if !self.merge_authors.covers(remote) && !adaptations {
            return Err(read_only());
        }
        let current = self.get_merge_request(remote, number)?;
        // Another author's pull request is a source merge; this bot's own is an adaptation.
        // Only a source merge whose handler opted in may proceed without checks.
        let permitted = if current
            .author_login
            .eq_ignore_ascii_case(&self.identity.bot_login)
        {
            adaptations
                && current.source_branch.starts_with("artidezi/")
                && current.checks == ChecksState::Success
        } else {
            self.merge_authors.permits(remote, &current.author_login)
                && source_checks_permit(
                    current.checks,
                    self.without_checks
                        .merges
                        .permits(remote, &current.author_login),
                )
        };
        if current.head_commit != *expected_head
            || current.state != MergeRequestState::Open
            || current.draft
            || !permitted
        {
            return Err(invalid("source changed or is not eligible for merging"));
        }
        #[derive(Deserialize)]
        struct Merged {
            merged: bool,
            sha: String,
        }
        let response: Merged = self.mutate(remote, "PUT", &format!("/repos/{remote}/pulls/{number}/merge"),
            &json!({"sha":expected_head,"merge_method":match method { MergeMethod::Merge => "merge", MergeMethod::Rebase => "rebase" }}), 200)
            .map_err(|error| match error {
                // Conflicts, unmet repository rules and a moved head or base.
                ForgeError::Other(reason) if ["GitHub HTTP 405:", "GitHub HTTP 409:"].iter().any(|s| reason.starts_with(s)) => {
                    ForgeError::NotMergeable(number, reason)
                }
                other => other,
            })?;
        let sha = CommitSha(response.sha);
        if !response.merged || !sha.is_well_formed() {
            return Err(invalid("GitHub did not confirm the merge"));
        }
        Ok(sha)
    }
    fn create_tag(&self, _: &str, _: &str, _: &CommitSha) -> Result<()> {
        Err(read_only())
    }
    fn issue_writes_allowed_for(&self, remote: &str) -> bool {
        self.issue_repositories.permits(remote)
    }
    fn list_open_issues_with_label(&self, remote: &str, label: &str) -> Result<Vec<Issue>> {
        self.lane(Deadline::NONE)
            .list_open_issues_with_label(remote, label)
    }
    fn list_closed_issues_with_label(
        &self,
        remote: &str,
        label: &str,
        since: Timestamp,
    ) -> Result<Vec<Issue>> {
        self.lane(Deadline::NONE)
            .list_closed_issues_with_label(remote, label, since)
    }
    fn get_issue(&self, remote: &str, number: u64) -> Result<IssueLookup> {
        self.lane(Deadline::NONE).get_issue(remote, number)
    }
    fn find_own_issues_with_marker(
        &self,
        remote: &str,
        marker: &str,
        since: Timestamp,
    ) -> Result<Vec<Issue>> {
        self.lane(Deadline::NONE)
            .find_own_issues_with_marker(remote, marker, since)
    }
    fn list_issue_comments(
        &self,
        remote: &str,
        number: u64,
        since: Option<Timestamp>,
    ) -> Result<Vec<IssueComment>> {
        self.lane(Deadline::NONE)
            .list_issue_comments(remote, number, since)
    }
    fn latest_issue_comments(
        &self,
        remote: &str,
        number: u64,
        limit: usize,
    ) -> Result<LatestIssueComments> {
        self.lane(Deadline::NONE)
            .latest_issue_comments(remote, number, limit)
    }
    fn create_issue(&self, remote: &str, issue: &NewIssue) -> Result<Issue> {
        self.lane(Deadline::NONE).create_issue(remote, issue)
    }
    fn comment_on_issue(&self, remote: &str, number: u64, body: &str) -> Result<IssueComment> {
        self.lane(Deadline::NONE)
            .comment_on_issue(remote, number, body)
    }
    fn close_issue(&self, remote: &str, number: u64) -> Result<Issue> {
        self.lane(Deadline::NONE).close_issue(remote, number)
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
    user: super::Author,
    state: String,
    #[serde(default)]
    labels: Vec<LabelRecord>,
    created_at: Timestamp,
    updated_at: Timestamp,
    #[serde(default)]
    closed_at: Option<Timestamp>,
    #[serde(default)]
    pull_request: Option<serde_json::Value>,
    /// How many conversation comments the issue has.
    #[serde(default)]
    comments: u64,
}

#[derive(Deserialize)]
struct LabelRecord {
    name: String,
}

impl IssueRecord {
    /// The issue, refusing a pull request that the issue endpoints also report.
    fn into_issue(self) -> Result<Issue> {
        if self.pull_request.is_some() {
            return Err(invalid(
                "GitHub reported a pull request instead of an issue",
            ));
        }
        let state = match self.state.as_str() {
            "open" => IssueState::Open,
            "closed" => IssueState::Closed {
                at: self.closed_at.unwrap_or(self.updated_at),
            },
            _ => return Err(invalid("GitHub returned an unknown issue state")),
        };
        Ok(Issue {
            number: self.number,
            url: self.html_url,
            title: self.title,
            body: self.body.unwrap_or_default(),
            author: crate::Actor {
                bot: self.user.is_bot(),
                login: self.user.login,
            },
            labels: self.labels.into_iter().map(|label| label.name).collect(),
            state,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

#[derive(Deserialize)]
struct IssueCommentRecord {
    id: u64,
    #[serde(default)]
    html_url: String,
    user: super::Author,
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
            author: crate::Actor {
                bot: self.user.is_bot(),
                login: self.user.login,
            },
            body: self.body,
            created_at: self.created_at,
        }
    }
}

#[derive(Deserialize)]
struct ReviewResponse {
    id: u64,
    #[serde(rename = "user")]
    author: super::Author,
    commit_id: String,
    #[serde(default)]
    body: String,
    state: String,
    #[serde(default)]
    submitted_at: Option<Timestamp>,
}
impl ReviewResponse {
    fn into_review(self) -> Result<crate::MergeRequestReview> {
        let head_commit = CommitSha(self.commit_id);
        if self.id == 0 || !head_commit.is_well_formed() {
            return Err(invalid("invalid GitHub review receipt"));
        }
        Ok(crate::MergeRequestReview {
            state: match self.state.as_str() {
                "COMMENTED" => crate::ReviewState::Commented,
                "APPROVED" => crate::ReviewState::Approved,
                "CHANGES_REQUESTED" => crate::ReviewState::ChangesRequested,
                "DISMISSED" => crate::ReviewState::Dismissed,
                _ => crate::ReviewState::Other,
            },
            id: self.id,
            author_bot: self.author.is_bot(),
            author_login: self.author.login,
            head_commit,
            body: self.body,
            submitted_at: self.submitted_at,
        })
    }
}

fn invalid(message: &str) -> ForgeError {
    ForgeError::Other(message.into())
}
fn read_only() -> ForgeError {
    invalid("GitHub operation is disabled by the adapter or repository publication scope")
}

/// How often a paged listing is read again after a page changed during the read.
const STABLE_LISTING_READS: usize = 3;

/// Every entry of a paged listing (100 per page), or an error; never a silently incomplete one.
/// GitHub pages by offset, so an entry that leaves an earlier page while later pages are read
/// shifts the rest and hides one of them, even when it returns before the read ends (a closed
/// issue that is reopened). A listing longer than one page therefore requests every page again
/// after its last one, the last included, conditionally so that an unchanged page is answered
/// with 304 and costs no rate limit. It compares each page's version (its ETag), not only the
/// entries it lists: any change to an entry, such as its `updated_at` moving on a close and a
/// reopen, changes the version. The read starts over when a page changed: at most
/// `STABLE_LISTING_READS` times, then a temporary error.
fn stable_pages<T: serde::de::DeserializeOwned>(
    reader: &GithubReader,
    page_path: impl Fn(usize) -> String,
    what: &str,
) -> Result<Vec<T>> {
    'read: for _ in 0..STABLE_LISTING_READS {
        let mut pages: Vec<(Vec<T>, String)> = Vec::new();
        loop {
            if pages.len() == super::MAX_OBSERVATION_PAGES {
                return Err(ForgeError::TooLarge(format!(
                    "GitHub {what} listing has more than {} entries; too large to read in one pass",
                    super::MAX_OBSERVATION_PAGES * 100
                )));
            }
            let (page, version): (Vec<T>, String) =
                reader.get_versioned(&page_path(pages.len() + 1))?;
            let last = page.len() < 100;
            pages.push((page, version));
            if last {
                break;
            }
        }
        if pages.len() > 1 {
            for (index, (_, version)) in pages.iter().enumerate() {
                let (_, again): (Vec<T>, String) = reader.get_versioned(&page_path(index + 1))?;
                if &again != version {
                    continue 'read;
                }
            }
        }
        return Ok(pages.into_iter().flat_map(|(page, _)| page).collect());
    }
    Err(ForgeError::Temporary(format!(
        "GitHub {what} listing kept changing while it was read; retry"
    )))
}

/// Not found (404), deleted or disabled (410), or moved (3xx).
fn not_found_or_moved(error: &ForgeError) -> bool {
    match error {
        ForgeError::NotFound { .. } => true,
        ForgeError::Other(reason) => {
            reason.starts_with("GitHub HTTP 410") || reason.starts_with("GitHub HTTP 3")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests;
