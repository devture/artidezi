// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Task creation, revisions and job building.

use artidezi_contract::time::Timestamp;
use std::collections::BTreeMap;

use artidezi_config::ResolvedProjectPolicy;
use artidezi_config::model::DeliveryMode;
use artidezi_config::resolve::{ResolvedRepository, TaskSelection};
use artidezi_contract::Job;
use artidezi_contract::attempt::AttemptRecord;
use artidezi_contract::common::{ArtifactRef, CommitSha, Outcome, RepositoryId};
use artidezi_contract::job::{JobRepository, PreviousAttempt};
use artidezi_contract::result::AgentResult;
use artidezi_forge::MergeRequestState as ForgeMergeRequestState;
use artidezi_git::bundle;
use artidezi_store::model::*;
use artidezi_store::new_id;
use git2::Oid;

use crate::prompt::{self, PROMPT_TEMPLATE_VERSION, PreviousAttemptSummary};
use crate::{Orchestrator, OrchestratorError, Result};

/// How much of a failed step's stdout and stderr a revision is shown, each.
const OUTPUT_TAIL_BYTES: u64 = 4 * 1024;

/// Everything a worker needs for one attempt, with bundles as artifact references.
#[derive(Clone, Debug)]
pub struct BuiltJob {
    pub job: Job,
    pub job_artifact: ArtifactRef,
    pub task_document: ArtifactRef,
}

impl Orchestrator {
    /// Queues another attempt for an open adaptation proposal while retaining its task and PR.
    pub fn revise_proposal(
        &mut self,
        task_id: &str,
        feedback: &str,
        actor: &str,
    ) -> Result<Attempt> {
        let mut task = self.db.get_task(task_id)?;
        if task.kind != TaskKind::PullRequest || task.delivery_mode != DeliveryMode::MergeRequest {
            return Err(OrchestratorError::Invalid(
                "only pull-request adaptation tasks have proposals to revise".into(),
            ));
        }
        if self
            .db
            .latest_attempt(task_id)?
            .is_some_and(|a| !a.state.is_terminal())
        {
            return Err(OrchestratorError::Invalid(
                "an evaluation is still active".into(),
            ));
        }
        let policy: ResolvedProjectPolicy = serde_json::from_str(&task.policy_snapshot)
            .map_err(|e| OrchestratorError::Invalid(e.to_string()))?;
        self.require_source_authority(&task, &policy)?;
        let source = crate::discovery::source_of(&task)?
            .ok_or_else(|| OrchestratorError::Invalid("task lacks source identity".into()))?;
        let repository = &policy.repositories[&source.repository_id];
        let current_source = self
            .forge(&repository.forge)?
            .get_merge_request(&repository.remote, source.number)?;
        if current_source.state != ForgeMergeRequestState::Open
            || current_source.head_commit != source.input.commit
        {
            return Err(OrchestratorError::Invalid(
                "source PR changed or is no longer open; evaluate it again instead".into(),
            ));
        }
        let proposals: Vec<_> = self
            .db
            .list_merge_requests(task_id)?
            .into_iter()
            .filter(|mr| mr.state == MergeRequestState::Open)
            .collect();
        if proposals.is_empty() {
            return Err(OrchestratorError::Invalid(
                "this task has no open adaptation proposal to revise".into(),
            ));
        }
        for proposal in proposals {
            let proposal_repo = policy
                .repositories
                .get(&proposal.repository_id)
                .ok_or_else(|| {
                    OrchestratorError::Invalid(
                        "adaptation proposal repository is no longer configured".into(),
                    )
                })?;
            let proposal_info = self
                .forge(&proposal.forge)?
                .get_merge_request(&proposal_repo.remote, proposal.number)
                .map_err(|_| {
                    OrchestratorError::Invalid("could not inspect the adaptation proposal".into())
                })?;
            if proposal_info.state != ForgeMergeRequestState::Open
                || proposal_info.source_branch != proposal.source_branch
                || proposal_info.target_branch != proposal_repo.branch
                || proposal_info.head_commit.as_str() != proposal.head_commit
            {
                return Err(OrchestratorError::Invalid(
                    "the adaptation proposal changed externally; review it manually".into(),
                ));
            }
        }
        task.repositories = self.resolve_bases(&policy)?;
        let number = self.db.list_attempts(task_id)?.len() as u32 + 1;
        let attempt = self.queue_attempt(&task, &policy, number, Some((feedback, actor)), None)?;
        self.db.set_task_state(task_id, TaskState::Working, actor)?;
        let mut tracked = self.db.get_pull_request_source(&source.tracking_id)?;
        if !tracked.paused {
            tracked.hold = None;
        }
        tracked.status = "Proposal revision queued".into();
        self.db.save_pull_request_source(&tracked)?;
        Ok(attempt)
    }

    /// Creates a manual task from authenticated input, freezes its policy and base commits, and
    /// queues the first attempt.
    pub fn create_manual_task(
        &mut self,
        project: &str,
        instructions: &str,
        created_by: &str,
        selection: &TaskSelection,
    ) -> Result<Task> {
        let outcomes = self
            .config
            .projects
            .get(project)
            .ok_or_else(|| OrchestratorError::Invalid(format!("unknown project {project}")))?
            .manual_task_outcomes();
        let policy = self.config.resolve_project(project, selection, outcomes)?;
        // A project that disables publication may still run a manual task locally and
        // retain the resulting proposal for review. Published tasks keep the normal forge
        // write guard.
        if policy.effects.publish_adaptation_merge_requests {
            self.require_policy_writes(&policy)?;
        }
        let now = Timestamp::now();
        let mut task = Task {
            id: new_id("tsk"),
            number: 0,
            project: project.to_owned(),
            kind: TaskKind::Manual,
            created_at: now,
            updated_at: now,
            created_by: created_by.to_owned(),
            instructions: instructions.to_owned(),
            delivery_mode: policy.delivery_mode,
            agent_profile: policy.agent_profile_name.clone(),
            policy_snapshot: serde_json::to_string(&policy)
                .map_err(|e| OrchestratorError::Invalid(e.to_string()))?,
            policy_digest: policy.digest(),
            state: TaskState::Working,
            repositories: vec![],
        };
        task.repositories = self.resolve_bases(&policy)?;
        self.db.insert_task(&task)?;
        self.queue_attempt(&task, &policy, 1, None, None)?;
        Ok(self.db.get_task(&task.id)?)
    }

    /// Queues another attempt with authenticated human feedback. The base is re-resolved so the
    /// revision starts from the current target branch.
    pub fn request_revision(
        &mut self,
        task_id: &str,
        feedback: &str,
        actor: &str,
    ) -> Result<Attempt> {
        self.request_revision_recording(task_id, feedback, actor, None)
    }

    /// [`Self::request_revision`], recording `event` on the task in the transaction that queues
    /// the revision's attempt: a revision that fails before it is queued leaves no event.
    pub(crate) fn request_revision_recording(
        &mut self,
        task_id: &str,
        feedback: &str,
        actor: &str,
        event: Option<(&str, serde_json::Value)>,
    ) -> Result<Attempt> {
        let mut task = self.db.get_task(task_id)?;
        if task.kind == TaskKind::PullRequest {
            if event.is_some() {
                return Err(OrchestratorError::Invalid(
                    "incoming-change revisions record no event of their own".into(),
                ));
            }
            return self.revise_pull_request(&task, feedback, actor);
        }
        if task.state.is_terminal() {
            return Err(OrchestratorError::Invalid(format!(
                "task {task_id} is {}",
                task.state.as_str()
            )));
        }
        if let Some(latest) = self.db.latest_attempt(task_id)?
            && !latest.state.is_terminal()
        {
            return Err(OrchestratorError::Invalid(format!(
                "attempt {} is still {}",
                latest.id,
                latest.state.as_str()
            )));
        }
        let policy: ResolvedProjectPolicy = serde_json::from_str(&task.policy_snapshot)
            .map_err(|e| OrchestratorError::Invalid(e.to_string()))?;
        if task.kind == TaskKind::Improvement {
            // Its PR and issue are on the instance its policy froze, and so are the inputs of
            // its revision, read-only context included.
            if let Some(reason) =
                crate::instance_guard::fix_inputs_instance_changed(&self.config, &task)?
            {
                return Err(OrchestratorError::Invalid(format!(
                    "{reason}; revise once it points at the fix's instance again"
                )));
            }
            self.require_fix_authority(&task)?;
            self.require_fix_slot(&task)?;
            task.repositories =
                self.resolve_bases_with(&policy, |id| self.fix_forge(&task, id)?.required())?;
        } else {
            if policy.effects.publish_adaptation_merge_requests {
                self.require_policy_writes(&policy)?;
            }
            task.repositories = self.resolve_bases(&policy)?;
        }
        let number = self.db.list_attempts(task_id)?.len() as u32 + 1;
        let attempt = self.queue_attempt(&task, &policy, number, Some((feedback, actor)), event)?;
        if task.state != TaskState::Working {
            self.db.set_task_state(task_id, TaskState::Working, actor)?;
        }
        Ok(attempt)
    }

    pub(crate) fn resolve_bases(
        &self,
        policy: &ResolvedProjectPolicy,
    ) -> Result<Vec<TaskRepository>> {
        self.resolve_bases_with(policy, |id| self.forge(&policy.repositories[id].forge))
    }

    /// [`Self::resolve_bases`], reaching each repository's forge through `forge`.
    pub(crate) fn resolve_bases_with<'s>(
        &'s self,
        policy: &ResolvedProjectPolicy,
        forge: impl Fn(&str) -> Result<&'s dyn artidezi_forge::ForgeAdapter>,
    ) -> Result<Vec<TaskRepository>> {
        let mut bases = vec![];
        for (id, repo) in &policy.repositories {
            let forge = forge(id)?;
            if repo.app_source {
                bases.push(self.resolve_app_source(id, repo, forge)?);
                continue;
            }
            let head = forge.branch_head(&repo.remote, &repo.branch)?;
            let cache = self.cache(&repo.forge, &repo.remote)?;
            let credentials = forge.git_credentials(&repo.remote)?;
            cache.fetch(
                &forge.clone_url(&repo.remote),
                &[&format!("+refs/heads/{0}:refs/heads/{0}", repo.branch)],
                credentials.as_ref(),
            )?;
            let oid = Oid::from_str(head.as_str())
                .map_err(|e| OrchestratorError::Invalid(e.to_string()))?;
            if !cache.has_commit(oid)
                || cache.resolve(&format!("refs/heads/{}", repo.branch))? != oid
            {
                return Err(OrchestratorError::Invalid(format!(
                    "forge reports {head} for {}@{} but the fetched branch differs; retry after the target settles",
                    repo.remote, repo.branch
                )));
            }
            bases.push(TaskRepository {
                repository_id: id.clone(),
                branch: repo.branch.clone(),
                base_commit: head.0,
            });
        }
        Ok(bases)
    }

    /// Fetches an app source, with its tags. A failure that will not pass by itself names it.
    pub(crate) fn resolve_app_source(
        &self,
        id: &str,
        repo: &ResolvedRepository,
        forge: &dyn artidezi_forge::ForgeAdapter,
    ) -> Result<TaskRepository> {
        let refname = format!("refs/heads/{}", repo.branch);
        let fetch = || -> Result<Oid> {
            let cache = self.app_source_cache(&repo.forge, &repo.remote)?;
            cache.fetch_pruning(
                &forge.clone_url(&repo.remote),
                &[&format!("+{refname}:{refname}"), "+refs/tags/*:refs/tags/*"],
                forge.git_credentials(&repo.remote)?.as_ref(),
            )?;
            Ok(cache.resolve(&refname)?)
        };
        match fetch() {
            Ok(head) => Ok(TaskRepository {
                repository_id: id.to_owned(),
                branch: repo.branch.clone(),
                base_commit: head.to_string(),
            }),
            Err(error)
                if error.is_temporary()
                    || matches!(
                        error,
                        OrchestratorError::Forge(artidezi_forge::ForgeError::RetryAfter { .. })
                    ) =>
            {
                Err(error)
            }
            Err(error) => Err(OrchestratorError::Invalid(format!(
                "could not fetch app source {id} ({}): {error}",
                repo.remote
            ))),
        }
    }

    fn snapshot_bundle(
        &self,
        policy: &ResolvedProjectPolicy,
        task_repo: &TaskRepository,
    ) -> Result<ArtifactRef> {
        let repo = &policy.repositories[&task_repo.repository_id];
        let cache = if repo.app_source {
            self.app_source_cache(&repo.forge, &repo.remote)?
        } else {
            self.cache(&repo.forge, &repo.remote)?
        };
        let oid = Oid::from_str(&task_repo.base_commit)
            .map_err(|e| OrchestratorError::Invalid(e.to_string()))?;
        // `git clone` only takes branches and tags from a bundle, so the snapshot is published under
        // the branch name itself, pinned to the recorded base.
        let refname = format!("refs/heads/{}", task_repo.branch);
        cache.set_ref(&refname, oid, "task base")?;
        let tmp = self
            .artifacts
            .root()
            .join("tmp")
            .join(format!("snapshot-{}.bundle", new_id("b")));
        let mut refs = vec![refname.as_str()];
        if repo.app_source {
            refs.push("--tags");
        }
        bundle::create(cache.path(), &tmp, &refs)?;
        let artifact = self.artifacts.put_file(&tmp)?;
        let _ = std::fs::remove_file(&tmp);
        Ok(artifact)
    }

    fn queue_attempt(
        &mut self,
        task: &Task,
        policy: &ResolvedProjectPolicy,
        number: u32,
        revision: Option<(&str, &str)>,
        event: Option<(&str, serde_json::Value)>,
    ) -> Result<Attempt> {
        let (attempt, not_offered) = self.build_attempt(task, policy, number, revision)?;
        self.db.insert_attempt_recording(&attempt, event)?;
        self.record_improvements_not_offered(task, &attempt, not_offered)?;
        Ok(attempt)
    }

    /// Builds an attempt and its job. Also returns why improvements were not offered when the
    /// job would have offered them, for the caller to record once the attempt is stored.
    pub(crate) fn build_attempt(
        &mut self,
        task: &Task,
        policy: &ResolvedProjectPolicy,
        number: u32,
        revision: Option<(&str, &str)>,
    ) -> Result<(Attempt, Option<String>)> {
        let attempt_id = new_id("att");

        // Previous attempt context for revisions.
        let mut previous_summary_storage: Option<(AttemptRecord, Option<AgentResult>, String)> =
            None;
        let mut previous_input: Option<PreviousAttempt> = None;
        if let Some((feedback, _)) = revision
            && let Some(prev) = self.db.latest_attempt(&task.id)?
            && let Some(record_ref) = &prev.attempt_record
        {
            let record: AttemptRecord = self.artifacts.get_json(record_ref)?;
            let result: Option<AgentResult> = prev
                .result
                .as_ref()
                .and_then(|r| self.artifacts.get_json(r).ok());
            let mut commit_bundles = BTreeMap::new();
            for repo in &record.repositories {
                if let Some(series) = &repo.series
                    && let Some(bundle) = &series.bundle
                {
                    commit_bundles.insert(repo.id.clone(), bundle.clone());
                }
            }
            previous_input = Some(PreviousAttempt {
                attempt_number: prev.number,
                attempt_document: record_ref.clone(),
                result_document: prev.result.clone(),
                commit_bundles,
            });
            previous_summary_storage = Some((record, result, feedback.to_owned()));
        }

        let mut repositories = vec![];
        for task_repo in &task.repositories {
            let resolved = &policy.repositories[&task_repo.repository_id];
            repositories.push(JobRepository {
                id: RepositoryId::new(task_repo.repository_id.clone()),
                access: resolved.access,
                branch: task_repo.branch.clone(),
                base_commit: CommitSha(task_repo.base_commit.clone()),
                snapshot_bundle: self.snapshot_bundle(policy, task_repo)?,
                includes_tags: resolved.app_source,
                input_refs: policy
                    .source_pull_request
                    .as_ref()
                    .filter(|source| source.repository_id == task_repo.repository_id)
                    .map(|source| vec![source.input.clone()])
                    .unwrap_or_default(),
                setup_recipe: resolved.setup_recipe.clone(),
                verification_recipe: resolved.verification_recipe.clone(),
                allowed_paths: resolved.allowed_paths.clone(),
                tagging: resolved.tagging.clone(),
            });
        }

        let mut job = Job {
            schema_version: artidezi_contract::job::JOB_SCHEMA_VERSION,
            attempt_id: attempt_id.as_str().into(),
            task_id: task.id.as_str().into(),
            attempt_number: number,
            prompt_template_version: PROMPT_TEMPLATE_VERSION,
            agent_profile: policy.agent_profile.clone(),
            worker_requirements: policy.worker_requirements.clone(),
            network: policy.network.clone(),
            limits: policy.limits,
            // A revision has a published proposal, which waiting would leave unattended.
            allowed_outcomes: policy
                .allowed_outcomes
                .iter()
                .copied()
                .filter(|outcome| *outcome != Outcome::RetryLater || revision.is_none())
                .collect(),
            repositories,
            task_document: ArtifactRef {
                sha256: "0".repeat(64),
                size: 0,
            },
            previous_attempt: previous_input,
            improvements: None,
        };
        let mut improvements_not_offered = None;
        if let Some(mut section) = job_improvements(task, policy) {
            // The assessment never waits for a listing: it uses the reporting job's cached ones,
            // and without a current one, no findings are offered.
            match self.issue_snapshot(policy, &section.repositories, Timestamp::now()) {
                Ok(snapshot) => {
                    section.snapshot = Some(snapshot);
                    job.improvements = Some(section);
                }
                Err(reason) => improvements_not_offered = Some(reason),
            }
        }

        let previous_summary = previous_summary_storage
            .as_ref()
            .map(|(record, result, feedback)| {
                let mut commit_messages = vec![];
                let mut verification_summary = vec![];
                let mut failed_output = vec![];
                for repo in &record.repositories {
                    if let Some(series) = &repo.series {
                        commit_messages.extend(
                            series
                                .commits
                                .iter()
                                .map(|c| format!("{}: {}", repo.id, c.message)),
                        );
                    }
                    for step in &repo.verification {
                        verification_summary.push(format!(
                            "{} / {}: {}",
                            repo.id,
                            step.name,
                            match (step.skipped, step.timed_out, step.exit_code) {
                                (true, _, _) => "skipped".to_owned(),
                                (_, true, _) => "timed out".to_owned(),
                                (_, _, Some(0)) => "passed".to_owned(),
                                (_, _, Some(code)) => format!("failed with exit code {code}"),
                                _ => "did not run".to_owned(),
                            }
                        ));
                        if !step.skipped && step.exit_code != Some(0) {
                            for (stream, output) in
                                [("stdout", &step.stdout), ("stderr", &step.stderr)]
                            {
                                if let Some(tail) = self.output_tail(output.as_ref()) {
                                    failed_output.push((
                                        format!("{} / {} ({stream})", repo.id, step.name),
                                        tail,
                                    ));
                                }
                            }
                        }
                    }
                }
                PreviousAttemptSummary {
                    number: record_number(record, &job),
                    result: result.as_ref(),
                    commit_messages,
                    verification_summary,
                    failed_output,
                    human_feedback: feedback,
                }
            })
            .or_else(|| {
                revision.map(|(feedback, _)| PreviousAttemptSummary {
                    number: number - 1,
                    result: None,
                    commit_messages: vec![],
                    verification_summary: vec![],
                    failed_output: vec![],
                    human_feedback: feedback,
                })
            });
        let nonce = prompt::fence_nonce();
        let mut ci_log_context = String::new();
        if let Some(source) = &policy.source_pull_request {
            let remote = &policy.repositories[&source.repository_id].remote;
            for (index, log) in source.ci_logs.iter().enumerate() {
                use std::fmt::Write as _;
                let metadata = serde_json::to_string(log)
                    .map_err(|e| OrchestratorError::Invalid(e.to_string()))?;
                writeln!(
                    ci_log_context,
                    "CI job {} from {} at {}: {metadata}",
                    index + 1,
                    remote,
                    source.input.commit
                )
                .unwrap();
                if let Some(artifact) = &log.excerpt {
                    let bytes = self.artifacts.get(artifact)?;
                    let excerpt = String::from_utf8(bytes).map_err(|_| {
                        OrchestratorError::Invalid("stored CI log excerpt is not UTF-8".into())
                    })?;
                    writeln!(
                        ci_log_context,
                        "{}\n",
                        prompt::fence(&format!("CI_LOG_{}", index + 1), &nonce, &excerpt)
                    )
                    .unwrap();
                }
            }
        }
        if ci_log_context.len() > 8 * 1024 {
            return Err(OrchestratorError::Invalid(
                "rendered CI log context exceeds 8 KiB".into(),
            ));
        }
        let document = prompt::render(
            policy,
            &job,
            &task.instructions,
            previous_summary.as_ref(),
            &ci_log_context,
            &nonce,
        );
        job.task_document = self.artifacts.put(document.as_bytes())?;

        let problems = artidezi_contract::validate::validate_job(&job);
        if !problems.is_empty() {
            return Err(OrchestratorError::Invalid(format!(
                "built job is invalid: {problems:?}"
            )));
        }
        let job_artifact = self.artifacts.put_json(&job)?;

        let now = Timestamp::now();
        let attempt = Attempt {
            id: attempt_id,
            task_id: task.id.clone(),
            number,
            state: AttemptState::Queued,
            created_at: now,
            updated_at: now,
            worker_pool: policy.worker_pool.clone(),
            job: job_artifact,
            human_feedback: revision.map(|(f, _)| f.to_owned()),
            not_before: None,
            attempt_record: None,
            result: None,
            outcome: None,
            validation_problems: vec![],
        };
        Ok((attempt, improvements_not_offered))
    }

    /// The end of a step's recorded output. Output that is empty or gone is none.
    fn output_tail(&self, output: Option<&ArtifactRef>) -> Option<String> {
        let bytes = self.artifacts.tail(output?, OUTPUT_TAIL_BYTES).ok()?;
        let text = String::from_utf8_lossy(&bytes).trim().to_owned();
        (!text.is_empty()).then_some(text)
    }

    pub fn load_job(&self, attempt: &Attempt) -> Result<Job> {
        Ok(self.artifacts.get_json(&attempt.job)?)
    }
}

fn record_number(_record: &AttemptRecord, job: &Job) -> u32 {
    job.previous_attempt
        .as_ref()
        .map(|p| p.attempt_number)
        .unwrap_or(job.attempt_number - 1)
}

/// The improvements a job offers: only assessments of incoming changes whose frozen policy
/// carries the block. Issues may go to the read_write repositories and the listed report-only
/// ones. The snapshot of existing issues is added by the caller.
fn job_improvements(
    task: &Task,
    policy: &ResolvedProjectPolicy,
) -> Option<artidezi_contract::improvements::JobImprovements> {
    use artidezi_contract::common::RepositoryAccess;
    let improvements = policy.improvements.as_ref()?;
    if task.kind != TaskKind::PullRequest || policy.source_pull_request.is_none() {
        return None;
    }
    let repositories: Vec<RepositoryId> = task
        .repositories
        .iter()
        .map(|r| &r.repository_id)
        .filter(|id| {
            policy.repositories.get(*id).is_some_and(|repository| {
                repository.access == RepositoryAccess::ReadWrite
                    || improvements.report_repositories.contains(id)
            })
        })
        .map(|id| RepositoryId::new(id.clone()))
        .collect();
    (!repositories.is_empty()).then(|| artidezi_contract::improvements::JobImprovements {
        level: improvements.level,
        instructions: improvements.instructions.clone(),
        max_issues: improvements.max_issues_per_review,
        repositories,
        snapshot: None,
    })
}
