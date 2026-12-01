// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! In-process forge for the offline test suite. Repositories are local bare git repositories the
//! orchestrator's cache fetches from and pushes to over the filesystem; merge requests, checks and
//! tags are kept in memory. Merging really updates the target branch so later tasks see it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use artidezi_contract::common::CommitSha;
use artidezi_git::cache::HttpsCredentials;
use git2::{Oid, Repository};

use crate::*;

/// Entries one observation listing reports at most, as the real adapters allow.
const OBSERVATION_LISTING_LIMIT: usize = 2_000;

#[derive(Clone, Debug)]
struct StoredMergeRequest {
    info: MergeRequestInfo,
}

#[derive(Default)]
struct State {
    next_number: u64,
    /// Keyed by (remote, number).
    merge_requests: BTreeMap<(String, u64), StoredMergeRequest>,
    /// Keyed by (remote, tag name).
    tags: BTreeMap<(String, String), CommitSha>,
    /// Check results a test wants a merge request to report, keyed by (remote, source branch).
    checks: BTreeMap<(String, String), ChecksState>,
    fail_next_create: BTreeSet<String>,
    lose_next_create_response: BTreeSet<String>,
    fail_next_branch_head: BTreeSet<String>,
    reviews: BTreeMap<(String, u64), Vec<MergeRequestReview>>,
    /// Issues and pull requests that attention observation lists, keyed by (remote, number).
    threads: BTreeMap<(String, u64), ObservedThread>,
    comments: Vec<(String, ObservedComment)>,
    /// Observation requests served, for tests that count forge load.
    observation_requests: u64,
    /// Full merge request reads, which on real forges also read checks.
    merge_request_reads: u64,
    /// Review listings served, by observation or discovery.
    review_reads: u64,
    fail_next_observation: BTreeSet<String>,
    fail_next_reviews: BTreeSet<String>,
    /// Target branches of pull requests only put where observation lists them; `main` otherwise.
    observed_targets: BTreeMap<(String, u64), String>,
    /// Threads whose comments, reviews and target cannot be read.
    unreadable: BTreeSet<(String, u64)>,
}

/// Clones share the same in-memory state, so a test can keep a handle after boxing one for the
/// orchestrator.
#[derive(Clone)]
pub struct FakeForge {
    root: PathBuf,
    state: Arc<Mutex<State>>,
}

fn check_results(checks: ChecksState) -> Option<Vec<CheckResult>> {
    let status = match checks {
        ChecksState::Absent => return Some(Vec::new()),
        ChecksState::Pending => "pending",
        ChecksState::Inconclusive => "skipped",
        ChecksState::Success => "success",
        ChecksState::Failure => "failure",
    };
    Some(vec![CheckResult {
        kind: CheckResultKind::CommitStatus,
        name: "fake/ci".into(),
        status: status.into(),
        conclusion: None,
    }])
}

impl FakeForge {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            state: Arc::new(Mutex::new(State {
                next_number: 1,
                ..Default::default()
            })),
        }
    }

    pub fn repo_path(&self, remote: &str) -> PathBuf {
        self.root.join(format!("{remote}.git"))
    }

    /// Creates the bare repository for `remote` if missing.
    pub fn ensure_repository(&self, remote: &str) -> Result<Repository> {
        let path = self.repo_path(remote);
        if path.exists() {
            return Ok(Repository::open_bare(&path)?);
        }
        std::fs::create_dir_all(&path).map_err(|e| ForgeError::Other(e.to_string()))?;
        Ok(Repository::init_bare(&path)?)
    }

    fn open(&self, remote: &str) -> Result<Repository> {
        Repository::open_bare(self.repo_path(remote)).map_err(|_| ForgeError::NotFound {
            entity: "repository",
            id: remote.to_owned(),
        })
    }

    /// Lets a test decide what checks a merge request reports.
    pub fn set_checks(&self, remote: &str, source_branch: &str, state: ChecksState) {
        self.state
            .lock()
            .unwrap()
            .checks
            .insert((remote.to_owned(), source_branch.to_owned()), state);
    }

    /// Simulates a forge outage after the branch push but before a merge request is created.
    pub fn fail_next_create(&self, remote: &str) {
        self.state
            .lock()
            .unwrap()
            .fail_next_create
            .insert(remote.to_owned());
    }

    /// Simulates a merge request that is created although its response never arrives.
    pub fn lose_next_create_response(&self, remote: &str) {
        self.state
            .lock()
            .unwrap()
            .lose_next_create_response
            .insert(remote.to_owned());
    }

    /// Simulates a transient forge failure on the next branch-head lookup.
    pub fn fail_next_branch_head(&self, remote: &str) {
        self.state
            .lock()
            .unwrap()
            .fail_next_branch_head
            .insert(remote.to_owned());
    }

    /// Puts an issue or pull request where observation lists it, replacing one with its number.
    pub fn put_thread(&self, remote: &str, thread: ObservedThread) {
        self.state
            .lock()
            .unwrap()
            .threads
            .insert((remote.to_owned(), thread.number), thread);
    }

    /// Adds a conversation comment and moves its thread's update time, as forges do.
    pub fn add_comment(&self, remote: &str, comment: ObservedComment) {
        let mut state = self.state.lock().unwrap();
        if let Some(thread) = state.threads.get_mut(&(remote.to_owned(), comment.number)) {
            thread.comments += 1;
            thread.updated_at = thread.updated_at.max(comment.updated_at);
        }
        state.comments.push((remote.to_owned(), comment));
    }

    /// Deletes a conversation comment. Forges list no deletions; `moved` is the update time its
    /// thread moves to, if the forge moves it at all.
    pub fn delete_comment(&self, remote: &str, id: u64, moved: Option<Timestamp>) {
        let mut state = self.state.lock().unwrap();
        let Some(index) = state
            .comments
            .iter()
            .position(|(r, comment)| r == remote && comment.id == id)
        else {
            return;
        };
        let (_, comment) = state.comments.remove(index);
        if let Some(thread) = state.threads.get_mut(&(remote.to_owned(), comment.number)) {
            thread.comments = thread.comments.saturating_sub(1);
            if let Some(at) = moved {
                thread.updated_at = thread.updated_at.max(at);
            }
        }
    }

    /// Adds a review of a pull request and moves its update time.
    pub fn add_review(&self, remote: &str, number: u64, review: MergeRequestReview) {
        let mut state = self.state.lock().unwrap();
        if let (Some(thread), Some(at)) = (
            state.threads.get_mut(&(remote.to_owned(), number)),
            review.submitted_at,
        ) {
            thread.updated_at = thread.updated_at.max(at);
        }
        state
            .reviews
            .entry((remote.to_owned(), number))
            .or_default()
            .push(review);
    }

    /// Dismisses a review, as a maintainer can, and moves its pull request's update time to `at`.
    pub fn dismiss_review(&self, remote: &str, number: u64, id: u64, at: Timestamp) {
        let mut state = self.state.lock().unwrap();
        if let Some(thread) = state.threads.get_mut(&(remote.to_owned(), number)) {
            thread.updated_at = thread.updated_at.max(at);
        }
        for review in state
            .reviews
            .get_mut(&(remote.to_owned(), number))
            .into_iter()
            .flatten()
            .filter(|review| review.id == id)
        {
            review.state = ReviewState::Dismissed;
        }
    }

    /// Observation listings and reads served so far.
    pub fn observation_requests(&self) -> u64 {
        self.state.lock().unwrap().observation_requests
    }

    /// Review listings served so far.
    pub fn review_reads(&self) -> u64 {
        self.state.lock().unwrap().review_reads
    }

    /// Full merge request reads served so far.
    pub fn merge_request_reads(&self) -> u64 {
        self.state.lock().unwrap().merge_request_reads
    }

    /// Fails the next observation request for `remote` with a temporary error.
    pub fn fail_next_observation(&self, remote: &str) {
        self.state
            .lock()
            .unwrap()
            .fail_next_observation
            .insert(remote.to_owned());
    }

    /// Retargets a pull request put where observation lists it, moving its update time to `at`,
    /// as forges do.
    pub fn retarget_thread(&self, remote: &str, number: u64, branch: &str, at: Timestamp) {
        let mut state = self.state.lock().unwrap();
        if let Some(thread) = state.threads.get_mut(&(remote.to_owned(), number)) {
            thread.updated_at = thread.updated_at.max(at);
        }
        state
            .observed_targets
            .insert((remote.to_owned(), number), branch.to_owned());
    }

    /// Makes every read of one thread's comments, reviews or target fail for good, as a forge
    /// refuses a conversation too large to observe.
    pub fn fail_thread_reads(&self, remote: &str, number: u64) {
        self.state
            .lock()
            .unwrap()
            .unreadable
            .insert((remote.to_owned(), number));
    }

    fn unreadable(state: &State, remote: &str, number: u64) -> Result<()> {
        if state.unreadable.contains(&(remote.to_owned(), number)) {
            return Err(ForgeError::TooLarge(format!(
                "#{number}: more than {OBSERVATION_LISTING_LIMIT} entries; too large to observe"
            )));
        }
        Ok(())
    }

    /// Fails the next review listing for `remote` with a temporary error.
    pub fn fail_next_reviews(&self, remote: &str) {
        self.state
            .lock()
            .unwrap()
            .fail_next_reviews
            .insert(remote.to_owned());
    }

    fn observe(&self, remote: &str) -> Result<std::sync::MutexGuard<'_, State>> {
        let mut state = self.state.lock().unwrap();
        state.observation_requests += 1;
        if state.fail_next_observation.remove(remote) {
            return Err(ForgeError::Temporary("fake observation outage".into()));
        }
        Ok(state)
    }

    /// Simulates a human or another bot opening a merge request (for example Renovate).
    pub fn open_merge_request_as(
        &self,
        remote: &str,
        author: &str,
        request: &NewMergeRequest,
    ) -> Result<MergeRequestInfo> {
        self.create_as(remote, author, request)
    }

    fn create_as(
        &self,
        remote: &str,
        author: &str,
        request: &NewMergeRequest,
    ) -> Result<MergeRequestInfo> {
        let repo = self.open(remote)?;
        let head = repo
            .refname_to_id(&format!("refs/heads/{}", request.source_branch))
            .map_err(|_| ForgeError::NotFound {
                entity: "branch",
                id: request.source_branch.clone(),
            })?;
        let mut state = self.state.lock().unwrap();
        let number = state.next_number;
        state.next_number += 1;
        let checks = state
            .checks
            .get(&(remote.to_owned(), request.source_branch.clone()))
            .copied()
            .unwrap_or(ChecksState::Pending);
        let info = MergeRequestInfo {
            number,
            url: format!("fake://{remote}/merge_requests/{number}"),
            title: request.title.clone(),
            body: request.body.clone(),
            author_login: author.to_owned(),
            source_branch: request.source_branch.clone(),
            target_branch: request.target_branch.clone(),
            head_commit: CommitSha(head.to_string()),
            merge_commit: None,
            state: MergeRequestState::Open,
            draft: request.draft,
            checks,
            check_results: check_results(checks),
        };
        state.merge_requests.insert(
            (remote.to_owned(), number),
            StoredMergeRequest { info: info.clone() },
        );
        Ok(info)
    }

    /// Refreshes the stored head and checks from the live repository state.
    fn refresh(
        &self,
        remote: &str,
        repo: &Repository,
        stored: &mut StoredMergeRequest,
        state: &State,
    ) {
        if stored.info.state != MergeRequestState::Open {
            return;
        }
        if let Ok(head) = repo.refname_to_id(&format!("refs/heads/{}", stored.info.source_branch)) {
            stored.info.head_commit = CommitSha(head.to_string());
        }
        if let Some(checks) = state
            .checks
            .get(&(remote.to_owned(), stored.info.source_branch.clone()))
        {
            stored.info.checks = *checks;
            stored.info.check_results = check_results(*checks);
        }
    }
}

impl ForgeAdapter for FakeForge {
    fn observation_support(&self) -> ObservationSupport {
        ObservationSupport {
            threads: true,
            conditional_requests: false,
        }
    }
    fn list_threads(&self, remote: &str, since: Option<Timestamp>) -> Result<Vec<ObservedThread>> {
        let state = self.observe(remote)?;
        let threads: Vec<ObservedThread> = state
            .threads
            .iter()
            .filter(|((r, _), thread)| {
                r == remote
                    && match since {
                        Some(since) => thread.updated_at >= since,
                        None => thread.open,
                    }
            })
            .map(|(_, thread)| thread.clone())
            .collect();
        // As the real adapters refuse a listing too large for one pass.
        if threads.len() > OBSERVATION_LISTING_LIMIT {
            return Err(ForgeError::TooLarge(format!(
                "issues: more than {OBSERVATION_LISTING_LIMIT} entries; too large to observe"
            )));
        }
        Ok(threads)
    }
    fn list_comments_since(&self, remote: &str, since: Timestamp) -> Result<Vec<ObservedComment>> {
        let state = self.observe(remote)?;
        let comments: Vec<ObservedComment> = state
            .comments
            .iter()
            .filter(|(r, comment)| r == remote && comment.updated_at >= since)
            .map(|(_, comment)| comment.clone())
            .collect();
        // As the real adapters refuse a listing too large for one pass.
        if comments.len() > OBSERVATION_LISTING_LIMIT {
            return Err(ForgeError::TooLarge(format!(
                "comments: more than {OBSERVATION_LISTING_LIMIT} entries; too large to observe"
            )));
        }
        Ok(comments)
    }
    fn list_thread_comments(&self, remote: &str, number: u64) -> Result<Vec<ObservedComment>> {
        let state = self.observe(remote)?;
        Self::unreadable(&state, remote, number)?;
        Ok(state
            .comments
            .iter()
            .filter(|(r, comment)| r == remote && comment.number == number)
            .map(|(_, comment)| comment.clone())
            .collect())
    }
    fn protected_paths(&self) -> &'static [&'static str] {
        &[".github/workflows"]
    }
    fn git_push_workflow_credentials(&self, remote: &str) -> Result<Option<HttpsCredentials>> {
        self.git_push_credentials(remote)
    }
    fn proposals_for_branch(&self, remote: &str, branch: &str) -> Result<Vec<MergeRequestInfo>> {
        let numbers: Vec<_> = self
            .state
            .lock()
            .unwrap()
            .merge_requests
            .iter()
            .filter(|((r, _), mr)| r == remote && mr.info.source_branch == branch)
            .map(|((_, n), _)| *n)
            .collect();
        numbers
            .into_iter()
            .map(|n| self.get_merge_request(remote, n))
            .collect()
    }
    fn list_reviews(&self, remote: &str, number: u64) -> Result<Vec<MergeRequestReview>> {
        let mut state = self.state.lock().unwrap();
        state.review_reads += 1;
        if state.fail_next_reviews.remove(remote) {
            return Err(ForgeError::Temporary("fake review outage".into()));
        }
        Self::unreadable(&state, remote, number)?;
        Ok(state
            .reviews
            .get(&(remote.into(), number))
            .cloned()
            .unwrap_or_default())
    }
    fn create_comment_review(
        &self,
        remote: &str,
        number: u64,
        head: &CommitSha,
        body: &str,
    ) -> Result<MergeRequestReview> {
        if self.get_merge_request(remote, number)?.head_commit != *head {
            return Err(ForgeError::Other("source moved".into()));
        }
        let mut state = self.state.lock().unwrap();
        let reviews = state.reviews.entry((remote.into(), number)).or_default();
        let review = MergeRequestReview {
            state: Default::default(),
            id: reviews.len() as u64 + 1,
            author_login: "artidezi[bot]".into(),
            head_commit: head.clone(),
            body: body.into(),
            submitted_at: None,
            author_bot: true,
        };
        reviews.push(review.clone());
        Ok(review)
    }

    fn writes_allowed(&self) -> bool {
        true
    }
    fn merge_request_ref(&self, remote: &str, number: u64) -> Result<String> {
        Ok(format!(
            "refs/heads/{}",
            self.get_merge_request(remote, number)?.source_branch
        ))
    }
    fn clone_url(&self, remote: &str) -> String {
        self.repo_path(remote).display().to_string()
    }

    fn git_credentials(&self, _remote: &str) -> Result<Option<HttpsCredentials>> {
        Ok(None)
    }

    fn branch_head(&self, remote: &str, branch: &str) -> Result<CommitSha> {
        if self
            .state
            .lock()
            .unwrap()
            .fail_next_branch_head
            .remove(remote)
        {
            return Err(ForgeError::Other("simulated branch lookup failure".into()));
        }
        let repo = self.open(remote)?;
        let oid = repo
            .refname_to_id(&format!("refs/heads/{branch}"))
            .map_err(|_| ForgeError::NotFound {
                entity: "branch",
                id: branch.to_owned(),
            })?;
        Ok(CommitSha(oid.to_string()))
    }

    fn create_merge_request(
        &self,
        remote: &str,
        request: &NewMergeRequest,
    ) -> Result<MergeRequestInfo> {
        if self.state.lock().unwrap().fail_next_create.remove(remote) {
            return Err(ForgeError::Other(
                "simulated merge request creation failure".into(),
            ));
        }
        let created = self.create_as(remote, "artidezi[bot]", request)?;
        if self
            .state
            .lock()
            .unwrap()
            .lose_next_create_response
            .remove(remote)
        {
            return Err(ForgeError::Temporary("simulated lost response".into()));
        }
        Ok(created)
    }

    fn update_merge_request(
        &self,
        remote: &str,
        number: u64,
        title: &str,
        body: &str,
    ) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let stored = state
            .merge_requests
            .get_mut(&(remote.to_owned(), number))
            .ok_or_else(|| ForgeError::NotFound {
                entity: "merge request",
                id: number.to_string(),
            })?;
        stored.info.title = title.to_owned();
        stored.info.body = body.to_owned();
        Ok(())
    }

    fn pull_request_target(&self, remote: &str, number: u64) -> Result<String> {
        let state = self.observe(remote)?;
        Self::unreadable(&state, remote, number)?;
        let key = (remote.to_owned(), number);
        if let Some(stored) = state.merge_requests.get(&key) {
            return Ok(stored.info.target_branch.clone());
        }
        if !state
            .threads
            .get(&key)
            .is_some_and(|thread| thread.pull_request)
        {
            return Err(ForgeError::NotFound {
                entity: "pull request",
                id: number.to_string(),
            });
        }
        // A pull request a test only put where observation lists it targets `main`.
        Ok(state
            .observed_targets
            .get(&key)
            .cloned()
            .unwrap_or_else(|| "main".into()))
    }

    fn get_merge_request(&self, remote: &str, number: u64) -> Result<MergeRequestInfo> {
        // A pull request a test only put where observation lists it targets `main`.
        {
            let mut state = self.state.lock().unwrap();
            state.merge_request_reads += 1;
            if !state
                .merge_requests
                .contains_key(&(remote.to_owned(), number))
                && let Some(thread) = state
                    .threads
                    .get(&(remote.to_owned(), number))
                    .filter(|thread| thread.pull_request)
            {
                return Ok(MergeRequestInfo {
                    number,
                    url: format!("http://fake.invalid/{remote}/pulls/{number}"),
                    title: thread.title.clone(),
                    body: thread.body.clone(),
                    author_login: thread.author.login.clone(),
                    source_branch: format!("observed/{number}"),
                    target_branch: state
                        .observed_targets
                        .get(&(remote.to_owned(), number))
                        .cloned()
                        .unwrap_or_else(|| "main".into()),
                    head_commit: CommitSha("0".repeat(40)),
                    merge_commit: None,
                    state: if thread.open {
                        MergeRequestState::Open
                    } else {
                        MergeRequestState::Closed
                    },
                    draft: thread.draft,
                    checks: ChecksState::Absent,
                    check_results: Some(Vec::new()),
                });
            }
        }
        let repo = self.open(remote)?;
        let mut state = self.state.lock().unwrap();
        let snapshot_checks = State {
            checks: state.checks.clone(),
            ..Default::default()
        };
        let stored = state
            .merge_requests
            .get_mut(&(remote.to_owned(), number))
            .ok_or_else(|| ForgeError::NotFound {
                entity: "merge request",
                id: number.to_string(),
            })?;
        self.refresh(remote, &repo, stored, &snapshot_checks);
        Ok(stored.info.clone())
    }

    fn list_open_merge_requests(
        &self,
        remote: &str,
        author: Option<&str>,
    ) -> Result<Vec<MergeRequestInfo>> {
        let repo = self.open(remote)?;
        let mut state = self.state.lock().unwrap();
        let snapshot_checks = State {
            checks: state.checks.clone(),
            ..Default::default()
        };
        let mut result = vec![];
        for ((r, _), stored) in state.merge_requests.iter_mut() {
            if r != remote || stored.info.state != MergeRequestState::Open {
                continue;
            }
            if let Some(author) = author
                && stored.info.author_login != author
            {
                continue;
            }
            self.refresh(remote, &repo, stored, &snapshot_checks);
            result.push(stored.info.clone());
        }
        Ok(result)
    }

    fn merge(
        &self,
        remote: &str,
        number: u64,
        expected_head: &CommitSha,
        method: MergeMethod,
    ) -> Result<CommitSha> {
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
        let repo = self.open(remote)?;
        let target_ref = format!("refs/heads/{}", info.target_branch);
        let target = repo.refname_to_id(&target_ref)?;
        let head =
            Oid::from_str(&info.head_commit.0).map_err(|e| ForgeError::Other(e.to_string()))?;
        let result = if repo.graph_descendant_of(head, target)? || head == target {
            // Fast-forward. Both methods behave the same when the source is a descendant.
            repo.reference(&target_ref, head, true, "fake forge merge")?;
            head
        } else {
            match method {
                MergeMethod::Merge => {
                    let merge_base = repo.merge_base(target, head)?;
                    let ancestor = repo.find_commit(merge_base)?.tree()?;
                    let ours = repo.find_commit(target)?;
                    let theirs = repo.find_commit(head)?;
                    let mut index =
                        repo.merge_trees(&ancestor, &ours.tree()?, &theirs.tree()?, None)?;
                    if index.has_conflicts() {
                        return Err(ForgeError::NotMergeable(number, "conflicts".into()));
                    }
                    let tree = repo.find_tree(index.write_tree_to(&repo)?)?;
                    let sig = git2::Signature::now("fake forge", "forge@invalid")?;
                    repo.commit(
                        Some(&target_ref),
                        &sig,
                        &sig,
                        &format!("Merge request !{number}"),
                        &tree,
                        &[&ours, &theirs],
                    )?
                }
                MergeMethod::Rebase => {
                    return Err(ForgeError::NotMergeable(
                        number,
                        "fake forge does not rebase diverged branches".into(),
                    ));
                }
            }
        };
        let mut state = self.state.lock().unwrap();
        if let Some(stored) = state.merge_requests.get_mut(&(remote.to_owned(), number)) {
            stored.info.state = MergeRequestState::Merged;
            stored.info.merge_commit = Some(CommitSha(result.to_string()));
        }
        Ok(CommitSha(result.to_string()))
    }

    fn tag_commit(&self, remote: &str, name: &str) -> Result<Option<CommitSha>> {
        let tags = &self.state.lock().unwrap().tags;
        Ok(tags.get(&(remote.to_owned(), name.to_owned())).cloned())
    }

    fn create_tag(&self, remote: &str, name: &str, commit: &CommitSha) -> Result<()> {
        let repo = self.open(remote)?;
        let refname = format!("refs/tags/{name}");
        if repo.refname_to_id(&refname).is_ok() {
            return Err(ForgeError::Other(format!("tag {name} already exists")));
        }
        let oid = Oid::from_str(&commit.0).map_err(|e| ForgeError::Other(e.to_string()))?;
        repo.reference(&refname, oid, false, "fake forge tag")?;
        self.state
            .lock()
            .unwrap()
            .tags
            .insert((remote.to_owned(), name.to_owned()), commit.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(repo: &Repository, parent: Option<Oid>, file: &str, content: &str, msg: &str) -> Oid {
        let mut builder = match parent {
            Some(p) => repo
                .treebuilder(Some(&repo.find_commit(p).unwrap().tree().unwrap()))
                .unwrap(),
            None => repo.treebuilder(None).unwrap(),
        };
        let blob = repo.blob(content.as_bytes()).unwrap();
        builder.insert(file, blob, 0o100644).unwrap();
        let tree = repo.find_tree(builder.write().unwrap()).unwrap();
        let sig = git2::Signature::now("t", "t@invalid").unwrap();
        let parents: Vec<git2::Commit> = parent
            .map(|p| repo.find_commit(p).unwrap())
            .into_iter()
            .collect();
        let parent_refs: Vec<&git2::Commit> = parents.iter().collect();
        repo.commit(None, &sig, &sig, msg, &tree, &parent_refs)
            .unwrap()
    }

    #[test]
    fn merge_request_lifecycle_with_real_branch_updates() {
        let dir = tempfile::tempdir().unwrap();
        let forge = FakeForge::new(dir.path());
        let repo = forge.ensure_repository("org/role").unwrap();
        let base = commit(&repo, None, "a", "1", "base");
        repo.reference("refs/heads/main", base, true, "").unwrap();
        let feature = commit(&repo, Some(base), "a", "2", "feature");
        repo.reference("refs/heads/renovate/x", feature, true, "")
            .unwrap();

        forge.set_checks("org/role", "renovate/x", ChecksState::Success);
        let mr = forge
            .open_merge_request_as(
                "org/role",
                "renovate[bot]",
                &NewMergeRequest {
                    title: "Update x".into(),
                    body: "".into(),
                    source_branch: "renovate/x".into(),
                    target_branch: "main".into(),
                    draft: false,
                },
            )
            .unwrap();
        assert_eq!(mr.checks, ChecksState::Success);
        assert_eq!(
            forge
                .list_open_merge_requests("org/role", Some("renovate[bot]"))
                .unwrap()
                .len(),
            1
        );
        assert!(
            forge
                .list_open_merge_requests("org/role", Some("artidezi[bot]"))
                .unwrap()
                .is_empty()
        );

        let stale = CommitSha(base.to_string());
        assert!(matches!(
            forge.merge("org/role", mr.number, &stale, MergeMethod::Merge),
            Err(ForgeError::HeadMoved { .. })
        ));
        let merged = forge
            .merge("org/role", mr.number, &mr.head_commit, MergeMethod::Merge)
            .unwrap();
        assert_eq!(merged.0, feature.to_string());
        assert_eq!(
            forge.branch_head("org/role", "main").unwrap().0,
            feature.to_string()
        );
        assert_eq!(
            forge
                .get_merge_request("org/role", mr.number)
                .unwrap()
                .state,
            MergeRequestState::Merged
        );

        forge.create_tag("org/role", "v1", &merged).unwrap();
        assert!(forge.create_tag("org/role", "v1", &merged).is_err());
    }
}
