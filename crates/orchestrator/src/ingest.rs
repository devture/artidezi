// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Worker-facing side of the orchestrator: leasing, heartbeats and ingestion of attempt records.
//! Everything a worker uploads is re-validated here from the raw artifacts.

use artidezi_contract::time::{SignedDuration, Timestamp};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Instant;

use artidezi_config::ResolvedProjectPolicy;
use artidezi_contract::Job;
use artidezi_contract::attempt::{AttemptRecord, AttemptStatus};
use artidezi_contract::common::{ArtifactRef, RepositoryAccess, RepositoryId, SCHEMA_VERSION};
use artidezi_contract::result::AgentResult;
use artidezi_contract::validate::validate_result;
use artidezi_git::bundle;
use artidezi_git::publish::{ContentRules, inspect};
use artidezi_store::model::*;
use git2::Oid;
use sha2::{Digest, Sha256};

use crate::state::StateAccess;
use crate::{Orchestrator, OrchestratorError, Result};

/// Why a result judged invalid is rejected.
pub(crate) const REJECTED: &str = "The worker result was rejected";
/// The problem of a result whose validation a crash interrupted.
pub(crate) const UNFINISHED_VALIDATION: &str = "validation did not finish";
/// Why such a result is rejected.
pub(crate) const UNFINISHED_REJECTED: &str = "Validation of the worker result did not finish";

pub struct PreviousFiles {
    pub attempt_document: Vec<u8>,
    pub result_document: Option<Vec<u8>>,
    pub commit_bundles: BTreeMap<RepositoryId, PathBuf>,
}

/// A leased attempt with every input a worker needs, bundles as paths into the artifact store.
pub struct LeasedWork {
    pub attempt: Attempt,
    pub job: Job,
    pub job_bytes: Vec<u8>,
    pub task_document: Vec<u8>,
    pub snapshot_bundles: BTreeMap<RepositoryId, PathBuf>,
    pub input_ref_bundles: BTreeMap<(RepositoryId, String), PathBuf>,
    pub previous: Option<PreviousFiles>,
}

impl Orchestrator {
    pub fn lease(
        &mut self,
        worker_pool: &str,
        worker_id: &str,
        ttl: SignedDuration,
    ) -> Result<Option<LeasedWork>> {
        self.state_access().lease(worker_pool, worker_id, ttl)
    }

    pub fn heartbeat(
        &mut self,
        attempt_id: &str,
        worker_id: &str,
        ttl: SignedDuration,
    ) -> Result<()> {
        self.state_access().heartbeat(attempt_id, worker_id, ttl)
    }

    /// Stores the uploaded artifacts and record, validates everything, judges the attempt and
    /// applies the outcome (publication or a request for human attention).
    pub fn ingest(
        &mut self,
        attempt_id: &str,
        worker_id: &str,
        record_bytes: &[u8],
        artifact_files: &[(String, PathBuf)],
    ) -> Result<AttemptState> {
        let mut uploaded: BTreeMap<String, ArtifactRef> = BTreeMap::new();
        for (name, path) in artifact_files {
            uploaded.insert(name.clone(), self.artifacts.put_file(path)?);
        }
        let inspection = self
            .state_access()
            .inspect_bundles(attempt_id, record_bytes)?;
        self.ingest_stored(attempt_id, worker_id, record_bytes, uploaded, inspection)
    }

    /// Like [`Self::ingest`], for artifacts that were already stored (the HTTP upload path).
    pub fn ingest_stored(
        &mut self,
        attempt_id: &str,
        worker_id: &str,
        record_bytes: &[u8],
        uploaded: BTreeMap<String, ArtifactRef>,
        inspection: SeriesInspection,
    ) -> Result<AttemptState> {
        let attempt = self.db.get_attempt(attempt_id)?;
        self.state_access()
            .require_live_lease(&attempt, Timestamp::now())?;
        for (name, artifact) in &uploaded {
            if !self.artifacts.contains(artifact) {
                return Err(OrchestratorError::Invalid(format!(
                    "artifact {name} ({}) was not uploaded",
                    artifact.sha256
                )));
            }
        }
        let (record_bytes, uploaded) = use_controller_patches(record_bytes, uploaded, &inspection)?;
        let record_bytes = record_bytes.as_slice();
        let record_ref = self.artifacts.put(record_bytes)?;

        let record: std::result::Result<AttemptRecord, _> = serde_json::from_slice(record_bytes);
        let (result_ref, outcome) = match &record {
            Ok(record) => {
                let result_ref = record.result.as_ref().map(|r| r.document.clone());
                let outcome = result_ref
                    .as_ref()
                    .and_then(|r| self.artifacts.get_json::<AgentResult>(r).ok())
                    .map(|r| r.outcome);
                (result_ref, outcome)
            }
            Err(_) => (None, None),
        };
        self.db.record_upload(
            attempt_id,
            worker_id,
            &record_ref,
            result_ref.as_ref(),
            outcome,
        )?;

        let job = self.load_job(&attempt)?;
        let mut problems = vec![];
        let mut parsed: Option<(AttemptRecord, AgentResult)> = None;
        let mut transient_failure = None;
        match record {
            Ok(record) => {
                let (record_problems, result) =
                    self.validate_record(&attempt, &job, &record, &uploaded, &inspection)?;
                problems.extend(record_problems);
                transient_failure =
                    crate::recovery::transient_failure(&self.artifacts, &job, &record, &problems);
                if let Some(result) = result {
                    parsed = Some((record, result));
                }
            }
            Err(e) => problems.push(format!("attempt record does not parse: {e}")),
        }

        let state =
            self.db
                .judge_attempt(attempt_id, problems.clone(), job.improvements.is_some())?;
        // Outcome handlers read the stored record and result (for example, a workflow grant is
        // bound to the record digest), so they must see the attempt as recorded and judged, not
        // the leased snapshot loaded before the upload.
        let attempt = self.db.get_attempt(attempt_id)?;
        let task = self.db.get_task(&attempt.task_id)?;
        match (state, parsed) {
            (AttemptState::Valid, Some((record, result))) => {
                if let Err(error) = self.apply_outcome(&task, &attempt, &job, &record, &result) {
                    // The upload has already been judged and cannot be retried. Preserve any
                    // published proposals and make partial failure actionable instead of leaving
                    // the task working forever with no active attempt.
                    self.delivery_failed(
                        &task,
                        &attempt,
                        &error,
                        &format!("could not apply accepted attempt outcome: {error}"),
                    )?;
                }
            }
            _ => self.act_on_rejection(
                &task,
                &attempt,
                &problems,
                transient_failure,
                REJECTED,
                false,
            )?,
        }
        self.persist_forge_backoffs()?;
        Ok(state)
    }

    /// Acts on a result judged invalid: a transient execution failure is run again while its pool
    /// allows it, anything else is rejected. `recorded` says that the attempt's `attempt.rejected`
    /// event exists already, as when startup finishes a rejection that a crash interrupted
    /// ([`Self::resume_rejection`]).
    pub(crate) fn act_on_rejection(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        problems: &[String],
        transient_failure: Option<&'static str>,
        message: &str,
        recorded: bool,
    ) -> Result<()> {
        if let Some(reason) = transient_failure
            && self
                .config
                .worker_pools
                .get(&attempt.worker_pool)
                .is_some_and(|pool| pool.transient_failure_retries > 0)
            && self.retry_transient_execution(task, attempt, reason, problems, recorded)?
        {
            return Ok(());
        }
        if !recorded {
            self.db.record_event(
                Some(&task.id),
                Some(&attempt.id),
                "orchestrator",
                "attempt.rejected",
                serde_json::json!({"problems": problems}),
            )?;
        }
        self.reject_run(task, attempt, message)
    }

    /// A worker result could not be accepted: ask, evaluate its incoming change again, or revise
    /// the fix whose verification failed.
    ///
    /// Not atomic: a crash before it moved the task on leaves the task working with a rejected
    /// latest attempt, which startup acts on again ([`Self::resume_rejection`]). Each step can be
    /// repeated.
    pub(crate) fn reject_run(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        message: &str,
    ) -> Result<()> {
        if task.kind == TaskKind::PullRequest && !task.state.is_terminal() {
            return self.run_failed(task, attempt, message);
        }
        // A fix whose forge is another instance waits for it like an accepted result, and goes to
        // a person once it points back.
        if task.state != TaskState::NeedsHuman
            && !task.state.is_terminal()
            && self.hold_fix_for_instance(task, attempt)?
        {
            return Ok(());
        }
        if self.revise_failed_fix(task, attempt)? {
            return Ok(());
        }
        self.pause_task_source(task, HoldReason::FailedRun, message)?;
        if task.state != TaskState::NeedsHuman && !task.state.is_terminal() {
            self.db
                .set_task_state(&task.id, TaskState::NeedsHuman, "orchestrator")?;
        }
        Ok(())
    }

    fn validate_record(
        &self,
        attempt: &Attempt,
        job: &Job,
        record: &AttemptRecord,
        uploaded: &BTreeMap<String, ArtifactRef>,
        inspection: &SeriesInspection,
    ) -> Result<(Vec<String>, Option<AgentResult>)> {
        let mut problems = vec![];
        if record.schema_version != SCHEMA_VERSION {
            problems.push(format!(
                "attempt record schema_version {} is unsupported",
                record.schema_version
            ));
        }
        if record.attempt_id.as_str() != attempt.id {
            problems.push("attempt record names a different attempt".into());
        }
        if record.job != attempt.job {
            problems.push("attempt record answers a different job".into());
        }
        for entry in &record.artifacts {
            let expected = ArtifactRef {
                sha256: entry.sha256.clone(),
                size: entry.size,
            };
            match uploaded.get(&entry.name) {
                Some(actual) if actual == &expected => {}
                Some(_) => problems.push(format!(
                    "artifact {} differs from the uploaded file",
                    entry.name
                )),
                None if self.artifacts.contains(&expected) => {}
                None => problems.push(format!("artifact {} was not uploaded", entry.name)),
            }
        }
        if record.status != AttemptStatus::Completed {
            problems.push(format!("harness did not complete: {:?}", record.status));
        }

        // Result document.
        let mut result = None;
        match &record.result {
            None => problems.push("no result document".into()),
            Some(r) => match self.artifacts.get(&r.document) {
                Err(_) => problems.push("result document artifact is missing".into()),
                Ok(bytes) => {
                    if bytes.len() as u64 > job.limits.result_json_max_bytes {
                        problems.push("result document exceeds the size limit".into());
                    }
                    match serde_json::from_slice::<AgentResult>(&bytes) {
                        Ok(parsed) => {
                            problems.extend(validate_result(job, &parsed).into_iter().map(|p| p.0));
                            result = Some(parsed);
                        }
                        Err(e) => problems.push(format!("result document does not parse: {e}")),
                    }
                }
            },
        }

        // Repositories.
        let expected: BTreeSet<&RepositoryId> = job.repositories.iter().map(|r| &r.id).collect();
        let mut seen = BTreeSet::new();
        for collection in &record.repositories {
            if !seen.insert(&collection.id) {
                problems.push(format!("repository {} is reported twice", collection.id));
                continue;
            }
            let Some(job_repo) = job.repository(&collection.id) else {
                problems.push(format!(
                    "repository {} is not part of the job",
                    collection.id
                ));
                continue;
            };
            if collection.base_commit != job_repo.base_commit {
                problems.push(format!(
                    "repository {}: base commit differs from the job",
                    collection.id
                ));
            }
            if job_repo.access == RepositoryAccess::ReadOnly {
                if collection.read_only_violation {
                    problems.push(format!(
                        "repository {} is read_only but was modified",
                        collection.id
                    ));
                }
                continue;
            }
            if !collection.on_configured_branch {
                problems.push(format!(
                    "repository {}: HEAD is not on the configured branch",
                    collection.id
                ));
            }
            let Some(series) = &collection.series else {
                problems.push(format!("repository {}: no series collected", collection.id));
                if collection.head_commit != job_repo.base_commit {
                    problems.push(format!(
                        "repository {}: unreported commits could not be inspected",
                        collection.id
                    ));
                }
                continue;
            };
            let reported = result
                .as_ref()
                .and_then(|r| r.repositories.iter().find(|e| e.id == collection.id));
            let changed = reported.is_some_and(|r| r.changed);
            if changed {
                if !series.valid {
                    problems.push(format!(
                        "repository {}: series invalid: {}",
                        collection.id,
                        series.problems.join("; ")
                    ));
                    continue;
                }
                if series.commits.is_empty() {
                    problems.push(format!(
                        "repository {}: reported changed but has no commits",
                        collection.id
                    ));
                    continue;
                }
                // A proposal whose own verification failed is not worth publishing (decided
                // 2026-09-11): the attempt is invalid and a human sees the logs in the audit trail.
                if !job_repo.verification_recipe.is_empty() && collection.verification.is_empty() {
                    problems.push(format!(
                        "repository {}: verification recipe did not run",
                        collection.id
                    ));
                }
                if collection.verification.len() != job_repo.verification_recipe.len() {
                    problems.push(format!(
                        "repository {}: expected {} verification records, received {}",
                        collection.id,
                        job_repo.verification_recipe.len(),
                        collection.verification.len(),
                    ));
                }
                // Check the complete recipe against the orchestrator's frozen policy. This
                // establishes record consistency, not proof of execution on a compromised VM.
                for (expected, actual) in job_repo
                    .verification_recipe
                    .iter()
                    .zip(&collection.verification)
                {
                    if expected.name != actual.name
                        || expected.command != actual.command
                        || expected.cwd != actual.cwd
                    {
                        problems.push(format!(
                            "repository {}: verification record does not match configured step {}",
                            collection.id, expected.name,
                        ));
                    }
                }
                for step in &collection.verification {
                    let failure = match (step.skipped, step.timed_out, step.exit_code) {
                        (true, _, _) => Some("skipped".to_owned()),
                        (_, true, _) => Some("timed out".to_owned()),
                        (_, _, Some(0)) => None,
                        (_, _, Some(code)) => Some(format!("exit code {code}")),
                        (_, _, None) => Some("did not run".to_owned()),
                    };
                    if let Some(failure) = failure {
                        problems.push(verification_failure(
                            collection.id.as_str(),
                            &step.name,
                            &failure,
                        ));
                    }
                }
                let last = &series.commits[series.commits.len() - 1].sha;
                if last != &collection.head_commit
                    || reported.and_then(|r| r.head_commit.as_ref()) != Some(last)
                {
                    problems.push(format!(
                        "repository {}: head commit mismatch between result, series and checkout",
                        collection.id
                    ));
                    continue;
                }
                if series.bundle.is_none() {
                    problems.push(format!(
                        "repository {}: series has no bundle",
                        collection.id
                    ));
                    continue;
                }
                match inspection.problems.get(collection.id.as_str()) {
                    Some(found) => problems.extend(found.iter().cloned()),
                    None => problems.push(format!(
                        "repository {}: series was not inspected",
                        collection.id
                    )),
                }
            } else if !series.commits.is_empty() || collection.head_commit != job_repo.base_commit {
                problems.push(format!(
                    "repository {}: reported unchanged but HEAD moved",
                    collection.id
                ));
                if !inspection.inspected.contains(collection.id.as_str())
                    || series.commits.last().map(|commit| &commit.sha)
                        != Some(&collection.head_commit)
                {
                    problems.push(format!(
                        "repository {}: unreported commits could not be inspected",
                        collection.id
                    ));
                }
            }
        }
        // Whatever else is wrong with the result, what it did can still have broken a rule.
        for problem in inspection.problems.values().flatten() {
            if broke_a_rule(problem) && !problems.contains(problem) {
                problems.push(problem.clone());
            }
        }
        for missing in expected.difference(&seen) {
            problems.push(format!("repository {missing} is missing from the record"));
        }

        Ok((problems, result))
    }
}

/// The problem of a verification step that did not pass.
fn verification_failure(repository: &str, step: &str, failure: &str) -> String {
    format!("repository {repository}: verification step {step} failed: {failure}")
}

/// Whether failed verification is all that is wrong with a result.
pub(crate) fn only_verification_failed(record: &AttemptRecord, problems: &[String]) -> bool {
    !problems.is_empty()
        && problems.iter().all(|problem| {
            record.repositories.iter().any(|repository| {
                repository.verification.iter().any(|step| {
                    problem.starts_with(&verification_failure(
                        repository.id.as_str(),
                        &step.name,
                        "",
                    ))
                })
            })
        })
}

/// Whether a validation problem means that the run did what it must not do, rather than that it
/// broke. Only a person decides how to go on after that.
pub(crate) fn broke_a_rule(problem: &str) -> bool {
    [
        "attempt record names a different attempt",
        "attempt record answers a different job",
        "differs from the uploaded file",
        "base commit differs from the job",
        "is read_only but was modified",
        "is read_only and must not be reported",
        "is not part of the job",
        "tag proposal",
        "verification record does not match configured step",
        "message differs from the record",
        "outside allowed_paths",
        "with an invalid file mode",
        "adds submodule entry",
        "contains a gitlink entry",
        "pointing outside the tree",
        "unreported commits could not be inspected",
        "is not among the job's allowed outcomes",
    ]
    .iter()
    .any(|text| problem.contains(text))
}

/// The Git work on a worker's bundles. It can be slow on hostile input, so it runs before ingest
/// instead of under the operation lock.
#[derive(Debug, Default)]
pub struct SeriesInspection {
    problems: BTreeMap<String, Vec<String>>,
    inspected: BTreeSet<String>,
    patches: BTreeMap<String, ArtifactRef>,
}

impl StateAccess {
    /// Fetches and checks every returned series, and builds each patch from the Git objects.
    pub fn inspect_bundles(
        &self,
        attempt_id: &str,
        record_bytes: &[u8],
    ) -> Result<SeriesInspection> {
        let mut inspection = SeriesInspection::default();
        // Holds off cache compaction while libgit2 reads from the cache's packs.
        let _reading = self
            .cache_gate
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Ok(record) = serde_json::from_slice::<AttemptRecord>(record_bytes) else {
            return Ok(inspection);
        };
        let attempt = self.db.get_attempt(attempt_id)?;
        let job = self.load_job(&attempt)?;
        let timeout = u64::from(self.config.instance.limits.git_fetch_timeout_seconds);
        let deadline = Instant::now() + std::time::Duration::from_secs(timeout);
        for collection in &record.repositories {
            let job_repo = job.repositories.iter().find(|r| r.id == collection.id);
            let Some((job_repo, series)) = job_repo.zip(collection.series.as_ref()) else {
                continue;
            };
            let Some(bundle_ref) = series
                .bundle
                .as_ref()
                .filter(|_| !series.commits.is_empty())
            else {
                continue;
            };
            let (problems, patch, inspected) =
                self.inspect_series(&attempt, &job, job_repo, series, bundle_ref, deadline)?;
            let id = collection.id.to_string();
            inspection
                .problems
                .entry(id.clone())
                .or_default()
                .extend(problems);
            if inspected {
                inspection.inspected.insert(id.clone());
            }
            if let Some(patch) = patch {
                inspection.patches.insert(id, patch);
            }
        }
        Ok(inspection)
    }

    /// Fetches the series bundle into the trusted cache and re-checks the chain and content. The flag
    /// says whether the content was looked at.
    fn inspect_series(
        &self,
        attempt: &Attempt,
        job: &Job,
        job_repo: &artidezi_contract::job::JobRepository,
        series: &artidezi_contract::attempt::SeriesCollection,
        bundle_ref: &ArtifactRef,
        deadline: Instant,
    ) -> Result<(Vec<String>, Option<ArtifactRef>, bool)> {
        let mut problems = vec![];
        if series
            .commits
            .iter()
            .any(|commit| Oid::from_str(commit.sha.as_str()).is_err())
        {
            problems.push(format!("repository {}: malformed commit id", job_repo.id));
            return Ok((problems, None, false));
        }
        let task = self.db.get_task(&attempt.task_id)?;
        let policy: ResolvedProjectPolicy = serde_json::from_str(&task.policy_snapshot)
            .map_err(|e| OrchestratorError::Invalid(e.to_string()))?;
        let resolved = &policy.repositories[job_repo.id.as_str()];
        let cache = crate::open_cache(&self.caches_root, &resolved.forge, &resolved.remote)?;
        let limits = &self.config.instance.limits;
        if bundle_ref.size > limits.max_bundle_bytes {
            problems.push(format!(
                "repository {}: bundle has {} bytes, above the {} byte limit",
                job_repo.id, bundle_ref.size, limits.max_bundle_bytes
            ));
            return Ok((problems, None, false));
        }
        let Ok(bundle_path) = self.artifacts.path(bundle_ref) else {
            problems.push(format!("repository {}: bundle is missing", job_repo.id));
            return Ok((problems, None, false));
        };
        let refname = format!("refs/artidezi/attempts/{}/{}", attempt.id, job_repo.id);
        let remaining = || Some(deadline.saturating_duration_since(Instant::now()));
        if let Err(e) = bundle::verify(cache.path(), &bundle_path, remaining()) {
            problems.push(format!(
                "repository {}: bundle does not verify: {e}",
                job_repo.id
            ));
            return Ok((problems, None, false));
        }
        let head = &series.commits[series.commits.len() - 1].sha;
        if let Err(e) = bundle::fetch(
            cache.path(),
            &bundle_path,
            &[&format!("+{head}:{refname}")],
            remaining(),
        ) {
            problems.push(format!(
                "repository {}: cannot fetch bundle: {e}",
                job_repo.id
            ));
            return Ok((problems, None, false));
        }
        if series.commits.len() as u32 > job.limits.max_commits_per_repository {
            problems.push(format!("repository {}: too many commits", job_repo.id));
        }
        let mut oids = vec![];
        for commit in &series.commits {
            if commit.message.len() as u64 > job.limits.max_commit_message_bytes {
                problems.push(format!(
                    "repository {}: commit message too long",
                    job_repo.id
                ));
            }
            match Oid::from_str(commit.sha.as_str()) {
                Ok(oid) => oids.push(oid),
                Err(_) => problems.push(format!("repository {}: malformed commit id", job_repo.id)),
            }
        }
        let base = Oid::from_str(job_repo.base_commit.as_str())
            .map_err(|e| OrchestratorError::Invalid(e.to_string()))?;
        let rules = ContentRules {
            allowed_paths: job_repo.allowed_paths.clone(),
            max_file_bytes: job.limits.max_diff_bytes_per_repository,
        };
        // The record's messages become PR titles, so they must match what gets published.
        for (commit, oid) in series.commits.iter().zip(&oids) {
            let matches = cache
                .repo()
                .find_commit(*oid)
                .is_ok_and(|object| object.message_raw().unwrap_or("") == commit.message);
            if !matches {
                problems.push(format!(
                    "repository {}: commit {oid} message differs from the record",
                    job_repo.id
                ));
            }
        }
        // The walk ends at a commit that does not follow the one before it.
        let mut parent = base;
        let walked = oids.len() == series.commits.len()
            && oids.iter().all(|&oid| {
                let follows = cache.repo().find_commit(oid).is_ok_and(|commit| {
                    commit.parent_count() == 1 && commit.parent_id(0).ok() == Some(parent)
                });
                parent = oid;
                follows
            });
        problems.extend(
            inspect(cache.repo(), base, &oids, &rules)?
                .into_iter()
                .map(|p| format!("repository {}: {p}", job_repo.id)),
        );
        if !problems.is_empty() {
            return Ok((problems, None, walked));
        }
        let head =
            Oid::from_str(head.as_str()).map_err(|e| OrchestratorError::Invalid(e.to_string()))?;
        let patch = artidezi_git::series::patch(cache.repo(), base, head)?;
        if patch.len() as u64 > job.limits.max_diff_bytes_per_repository {
            problems.push(format!(
                "repository {}: diff is above the {} byte limit",
                job_repo.id, job.limits.max_diff_bytes_per_repository
            ));
            return Ok((problems, None, walked));
        }
        let _guard = self.artifacts.upload_guard();
        let artifact = ArtifactRef {
            sha256: hex::encode(Sha256::digest(&patch)),
            size: patch.len() as u64,
        };
        self.db
            .pin_artifact_upload(&attempt.id, &artifact, Timestamp::now())?;
        Ok((problems, Some(self.artifacts.put(&patch)?), walked))
    }
}

/// Reviewers see the patch built from the Git objects, not the one the worker claims.
fn use_controller_patches(
    record_bytes: &[u8],
    mut uploaded: BTreeMap<String, ArtifactRef>,
    inspection: &SeriesInspection,
) -> Result<(Vec<u8>, BTreeMap<String, ArtifactRef>)> {
    let Ok(mut record) = serde_json::from_slice::<AttemptRecord>(record_bytes) else {
        return Ok((record_bytes.to_vec(), uploaded));
    };
    for collection in &mut record.repositories {
        let patch = inspection.patches.get(collection.id.as_str());
        let Some((patch, series)) = patch.zip(collection.series.as_mut()) else {
            continue;
        };
        let previous = series.diff.replace(patch.clone());
        let entry = record
            .artifacts
            .iter_mut()
            .find(|entry| previous.as_ref().is_some_and(|p| p.sha256 == entry.sha256));
        if let Some(entry) = entry {
            entry.sha256.clone_from(&patch.sha256);
            entry.size = patch.size;
            uploaded.insert(entry.name.clone(), patch.clone());
        }
    }
    let bytes = serde_json::to_vec_pretty(&record)
        .map_err(|e| OrchestratorError::Invalid(e.to_string()))?;
    Ok((bytes, uploaded))
}

/// Every artifact a job references, so a worker may download exactly those and nothing else.
pub fn job_artifacts(job: &Job) -> Vec<ArtifactRef> {
    let mut refs = vec![job.task_document.clone()];
    for repo in &job.repositories {
        refs.push(repo.snapshot_bundle.clone());
        refs.extend(repo.input_refs.iter().map(|i| i.bundle.clone()));
    }
    if let Some(prev) = &job.previous_attempt {
        refs.push(prev.attempt_document.clone());
        refs.extend(prev.result_document.clone());
        refs.extend(prev.commit_bundles.values().cloned());
    }
    refs
}
