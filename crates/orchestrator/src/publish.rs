// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Applying a valid attempt's outcome: publication according to the task's delivery mode, or a
//! request for human attention. Repository code is never executed here: commits are re-created
//! from trees in the bare cache and the forge is re-checked before every push and merge.

use artidezi_contract::time::Timestamp;
use std::collections::BTreeSet;
use std::fmt::Write;

use artidezi_config::model::{DeliveryMode, ForgeProvider};
use artidezi_config::{ResolvedProjectPolicy, ResolvedRepository};
use artidezi_contract::Job;
use artidezi_contract::attempt::{AttemptRecord, RepositoryCollection};
use artidezi_contract::common::{CommitSha, Outcome, RepositoryAccess};
use artidezi_contract::result::AgentResult;
use artidezi_forge::{
    ChecksState, MergeMethod, MergeRequestInfo, MergeRequestState as ForgeMrState, NewMergeRequest,
};
use artidezi_git::publish::{recreate, recreate_rebased};
use artidezi_store::model::*;
use git2::Oid;

use crate::source_publish::{inline_code, limited, plain_note};
use crate::{Orchestrator, OrchestratorError, Result};

fn publish_ref(attempt_id: &str, collection: &RepositoryCollection) -> String {
    format!("refs/artidezi/publish/{attempt_id}/{}", collection.id)
}

/// What an attempt last planned to push to a repository.
struct ManualPlan {
    head: CommitSha,
    cache_ref: String,
    /// The target's head that the commits build on. Older releases did not record it, and always
    /// built on the base that the attempt started from.
    base: Option<String>,
}

fn policy_of(task: &Task) -> Result<ResolvedProjectPolicy> {
    serde_json::from_str(&task.policy_snapshot)
        .map_err(|e| OrchestratorError::Invalid(e.to_string()))
}

/// Whether a task may publish to GitHub through this path: manual tasks of projects that allow
/// it, and fix tasks, whose repositories the GitHub adapter grants publication only for projects
/// with a publishing assessment.
fn allows_github(policy: &ResolvedProjectPolicy) -> bool {
    policy.effects.allow_manual_github_publication || policy.improvement_fix.is_some()
}

/// Whether a person may retry `task`'s publication from its latest validated result without
/// another worker run: the task is held with a merge-request delivery, and that result is one
/// its kind publishes. This is the rule [`Orchestrator::retry_publication`] applies before it
/// checks current authority and newer evaluations; pages offer the retry by it.
pub fn can_retry_publication(task: &Task, latest: Option<&Attempt>) -> bool {
    holds_publication(task)
        && latest.is_some_and(|attempt| {
            attempt.state == AttemptState::Valid
                && attempt
                    .outcome
                    .is_some_and(|outcome| retries_outcome(task.kind, outcome))
        })
}

/// Whether `task` waits for a person with a delivery whose publication can be retried.
pub(crate) fn holds_publication(task: &Task) -> bool {
    let delivery = match task.kind {
        // An incoming change's merge-request delivery; automerge applies only to ArtiDezi's own work.
        TaskKind::PullRequest => task.delivery_mode == DeliveryMode::MergeRequest,
        TaskKind::Manual | TaskKind::Improvement => matches!(
            task.delivery_mode,
            DeliveryMode::MergeRequest | DeliveryMode::MergeRequestWithAutomerge
        ),
        TaskKind::Renovate => false,
    };
    delivery
        && matches!(
            task.state,
            TaskState::NeedsHuman | TaskState::WaitingToRetry
        )
}

/// Whether a validated result with `outcome` is delivered again by a publication retry: a
/// proposal, or an unchanged verdict of an incoming change or a fix's "no longer applies".
pub(crate) fn retries_outcome(kind: TaskKind, outcome: Outcome) -> bool {
    outcome == Outcome::Proposal
        || (outcome == Outcome::ApproveUntouched
            && matches!(kind, TaskKind::PullRequest | TaskKind::Improvement))
}

fn source_branch(task_id: &str) -> String {
    format!("artidezi/{task_id}")
}

fn tag_proposal_for(result: &AgentResult, collection: &RepositoryCollection) -> Option<String> {
    result
        .repositories
        .iter()
        .find(|r| r.id == collection.id)
        .and_then(|r| r.tag_proposal.clone())
}

fn render_body(
    task: &Task,
    attempt: &Attempt,
    result: &AgentResult,
    collection: &RepositoryCollection,
) -> String {
    let mut body = String::new();
    writeln!(body, "{}\n", limited(&result.summary, 10_000)).unwrap();
    if let Some(hint) = &result.risk_hint {
        writeln!(
            body,
            "**Agent's risk hint (advisory, not verified):** {:?}. {}\n",
            hint.level,
            plain_note(&hint.rationale)
        )
        .unwrap();
    }
    if !result.evidence.is_empty() {
        writeln!(body, "**Evidence cited by the agent (unverified):**\n").unwrap();
        for e in &result.evidence {
            writeln!(
                body,
                "- {:?}: {} {}",
                e.kind,
                inline_code(&e.source, 500),
                plain_note(&e.note)
            )
            .unwrap();
        }
        writeln!(body).unwrap();
    }
    if !collection.verification.is_empty() {
        writeln!(body, "**Local verification:** passed\n").unwrap();
        for step in &collection.verification {
            let status = match (step.skipped, step.timed_out, step.exit_code) {
                (true, _, _) => "skipped".to_owned(),
                (_, true, _) => "timed out".to_owned(),
                (_, _, Some(0)) => "passed".to_owned(),
                (_, _, Some(code)) => format!("exit code {code}"),
                _ => "not run".to_owned(),
            };
            writeln!(body, "- `{}`: {status}", step.name).unwrap();
        }
        writeln!(body).unwrap();
    }
    if let Some(tag) = tag_proposal_for(result, collection) {
        writeln!(
            body,
            "**Proposed release tag:** `{tag}` (created by ArtiDezi after merge)\n"
        )
        .unwrap();
    }
    writeln!(
        body,
        "---\nArtiDezi task `{}`, attempt {} (`{}`). Revisions replace this branch; every attempt stays in ArtiDezi's audit log.",
        task.id, attempt.number, attempt.id
    )
    .unwrap();
    body
}

impl Orchestrator {
    /// Re-attempt a publication from a validated manual result without invoking another worker.
    /// A fix task's result goes through the same gates as on arrival (the fix's current
    /// authority, a fresh confirmation of its issue, retirement of a fix whose issue ended), so
    /// it also takes back a "no longer applies" result.
    pub(crate) fn retry_manual_publication(&mut self, task_id: &str, actor: &str) -> Result<Task> {
        let mut task = self.db.get_task(task_id)?;
        if !matches!(task.kind, TaskKind::Manual | TaskKind::Improvement)
            || !holds_publication(&task)
        {
            return Err(OrchestratorError::Invalid(
                "only held manual merge-request tasks can retry publication".into(),
            ));
        }
        // A fix's PR and issue are on the instance its policy froze: nothing is retried, and
        // the task stays as it is, while its forge is another one.
        if let Some(reason) = self.fix_instance_changed(&task)? {
            return Err(OrchestratorError::Invalid(format!(
                "{reason}; retry once it points at the fix's instance again"
            )));
        }
        let attempt = self
            .db
            .latest_attempt(task_id)?
            .ok_or_else(|| OrchestratorError::Invalid("missing attempt".into()))?;
        if attempt.state != AttemptState::Valid {
            return Err(OrchestratorError::Invalid(
                "retry requires a validated result".into(),
            ));
        }
        let record: AttemptRecord = self.artifacts.get_json(
            attempt
                .attempt_record
                .as_ref()
                .ok_or_else(|| OrchestratorError::Invalid("missing record".into()))?,
        )?;
        let result: AgentResult = self.artifacts.get_json(
            attempt
                .result
                .as_ref()
                .ok_or_else(|| OrchestratorError::Invalid("missing result".into()))?,
        )?;
        let fix = task.kind == TaskKind::Improvement;
        if !retries_outcome(task.kind, result.outcome) {
            return Err(OrchestratorError::Invalid(
                "agent needs a new decision, not a publication retry".into(),
            ));
        }
        let job = self.load_job(&attempt)?;
        self.db.record_event(
            Some(task_id),
            Some(&attempt.id),
            actor,
            "publication.retry_requested",
            serde_json::json!({}),
        )?;
        self.db.set_task_state(task_id, TaskState::Working, actor)?;
        task.state = TaskState::Working;
        let delivered = if fix {
            self.apply_fix_outcome(&task, &attempt, &job, &record, &result)
        } else {
            self.publish_proposal(&task, &attempt, &job, &record, &result)
        };
        if let Err(error) = delivered {
            self.delivery_failed(
                &task,
                &attempt,
                &error,
                &format!("publication retry failed: {error}"),
            )?;
        }
        Ok(self.db.get_task(task_id)?)
    }

    /// Check frozen provider identity and the currently installed adapter before any write,
    /// including Git pushes which do not pass through the forge's HTTP implementation.
    pub(crate) fn require_repository_write(&self, resolved: &ResolvedRepository) -> Result<()> {
        self.require_repository_write_with_github(resolved, false)
    }

    pub(crate) fn require_repository_write_with_github(
        &self,
        resolved: &ResolvedRepository,
        allow_github: bool,
    ) -> Result<()> {
        if resolved.access != RepositoryAccess::ReadWrite
            || (!allow_github && resolved.forge_provider == ForgeProvider::Github)
            || self
                .config
                .forges
                .get(&resolved.forge)
                .is_none_or(|f| !allow_github && f.provider == ForgeProvider::Github)
            || !self.forge(&resolved.forge)?.writes_allowed()
        {
            return Err(OrchestratorError::Invalid(format!(
                "repository {}: forge is read-only; manual publication is unavailable, use Incoming changes for dry-run evaluation",
                resolved.remote
            )));
        }
        Ok(())
    }

    pub(crate) fn require_policy_writes(&self, policy: &ResolvedProjectPolicy) -> Result<()> {
        for repository in policy
            .repositories
            .values()
            .filter(|r| r.access == RepositoryAccess::ReadWrite)
        {
            self.require_repository_write_with_github(repository, allows_github(policy))?;
        }
        Ok(())
    }

    pub(crate) fn apply_outcome(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        job: &Job,
        record: &AttemptRecord,
        result: &AgentResult,
    ) -> Result<()> {
        if task.kind == TaskKind::Improvement {
            return self.apply_fix_outcome(task, attempt, job, record, result);
        }
        if task.kind == TaskKind::PullRequest {
            return if task.delivery_mode == DeliveryMode::Shadow {
                self.record_shadow_result(task, attempt, result)
            } else {
                self.publish_source_result(task, attempt, job, record, result)
            };
        }
        if task.delivery_mode == DeliveryMode::Shadow {
            return Err(OrchestratorError::Invalid(
                "manual tasks cannot use dry run".into(),
            ));
        }
        match result.outcome {
            Outcome::Proposal => self.publish_proposal(task, attempt, job, record, result),
            Outcome::ApproveUntouched => {
                // Renovate evaluation lands with the discovery poller; until then this outcome is
                // never allowed by a job, so reaching here means a human must look.
                self.needs_human(
                    task,
                    attempt,
                    "approve_untouched is not yet wired to a merge effect",
                )
            }
            Outcome::NeedsHuman => self.hold_for_person(
                task,
                attempt,
                HoldReason::Question,
                "agent asked for human input",
            ),
            // Only jobs of incoming changes offer it.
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

    /// Delivery stopped and only a person can decide what happens next.
    pub(crate) fn needs_human(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        reason: &str,
    ) -> Result<()> {
        self.hold_for_person(task, attempt, HoldReason::DeliveryStopped, reason)
    }

    /// Re-creates the series with the bot identity in the cache and returns the new head plus the
    /// cache ref that points at it.
    pub(crate) fn recreate_in_cache(
        &self,
        resolved: &ResolvedRepository,
        collection: &RepositoryCollection,
        attempt_id: &str,
    ) -> Result<(CommitSha, String)> {
        let cache = self.cache(&resolved.forge, &resolved.remote)?;
        let series = collection.series.as_ref().expect("validated series");
        let base = Oid::from_str(collection.base_commit.as_str())
            .map_err(|e| OrchestratorError::Invalid(e.to_string()))?;
        let oids: Vec<Oid> = series
            .commits
            .iter()
            .map(|c| {
                Oid::from_str(c.sha.as_str()).map_err(|e| OrchestratorError::Invalid(e.to_string()))
            })
            .collect::<Result<_>>()?;
        let created = recreate(cache.repo(), base, &oids, &self.bot)?;
        let head = *created.last().expect("non-empty series");
        let refname = publish_ref(attempt_id, collection);
        cache.set_ref(&refname, head, "publish")?;
        Ok((CommitSha(head.to_string()), refname))
    }

    pub(crate) fn recreate_in_cache_rebased(
        &self,
        resolved: &ResolvedRepository,
        collection: &RepositoryCollection,
        attempt_id: &str,
    ) -> Result<(CommitSha, String)> {
        let (_, head) = self.rebase_in_cache(resolved, collection)?;
        let refname = publish_ref(attempt_id, collection);
        self.cache(&resolved.forge, &resolved.remote)?.set_ref(
            &refname,
            head,
            "publish rebased",
        )?;
        Ok((CommitSha(head.to_string()), refname))
    }

    /// Re-creates the series on the current target without pointing a ref at it. Returns the
    /// target's head and the new head.
    fn rebase_in_cache(
        &self,
        resolved: &ResolvedRepository,
        collection: &RepositoryCollection,
    ) -> Result<(Oid, Oid)> {
        let cache = self.cache(&resolved.forge, &resolved.remote)?;
        let forge = self.forge(&resolved.forge)?;
        let series = collection.series.as_ref().expect("validated series");
        cache.fetch(
            &forge.clone_url(&resolved.remote),
            &[&format!("+refs/heads/{0}:refs/heads/{0}", resolved.branch)],
            forge.git_credentials(&resolved.remote)?.as_ref(),
        )?;
        let base = cache.resolve(&format!("refs/heads/{}", resolved.branch))?;
        let oids: Vec<Oid> = series
            .commits
            .iter()
            .map(|c| {
                Oid::from_str(c.sha.as_str()).map_err(|e| OrchestratorError::Invalid(e.to_string()))
            })
            .collect::<Result<_>>()?;
        let created = recreate_rebased(cache.repo(), base, &oids, &self.bot)?;
        Ok((base, *created.last().expect("non-empty series")))
    }

    fn push(&self, resolved: &ResolvedRepository, refspec: &str, expected_head: Oid) -> Result<()> {
        self.require_repository_write(resolved)?;
        self.push_after_check(resolved, refspec, expected_head)
    }

    fn push_after_check(
        &self,
        resolved: &ResolvedRepository,
        refspec: &str,
        expected_head: Oid,
    ) -> Result<()> {
        let forge = self.forge(&resolved.forge)?;
        let credentials = forge.git_push_credentials(&resolved.remote)?;
        let cache = self.cache(&resolved.forge, &resolved.remote)?;
        cache.push_with_lease(
            &forge.clone_url(&resolved.remote),
            refspec,
            credentials.as_ref(),
            expected_head,
        )?;
        Ok(())
    }

    fn push_with_github(
        &self,
        resolved: &ResolvedRepository,
        refspec: &str,
        expected_head: Oid,
        allow_github: bool,
        protected: bool,
    ) -> Result<()> {
        self.require_repository_write_with_github(resolved, allow_github)?;
        if !protected {
            return self.push_after_check(resolved, refspec, expected_head);
        }
        let forge = self.forge(&resolved.forge)?;
        let credentials = forge.git_push_workflow_credentials(&resolved.remote)?;
        self.cache(&resolved.forge, &resolved.remote)?
            .push_with_lease(
                &forge.clone_url(&resolved.remote),
                refspec,
                credentials.as_ref(),
                expected_head,
            )?;
        Ok(())
    }

    pub(crate) fn publish_proposal(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        _job: &Job,
        record: &AttemptRecord,
        result: &AgentResult,
    ) -> Result<()> {
        let policy = policy_of(task)?;
        if !policy.effects.publish_adaptation_merge_requests {
            return self.needs_human(
                task,
                attempt,
                "project does not permit publishing agent-authored changes",
            );
        }
        self.require_policy_writes(&policy)?;
        let changed: Vec<&RepositoryCollection> = record
            .repositories
            .iter()
            .filter(|c| {
                result
                    .repositories
                    .iter()
                    .any(|r| r.id == c.id && r.changed)
            })
            .collect();
        let protected = self.protected_repositories(&policy, record, result)?;
        if !self.workflow_publication_permitted(task, attempt, &policy, record, &protected)? {
            return self.needs_human(
                task,
                attempt,
                "Protected CI path changes require task-specific human authorization; publication withheld",
            );
        }

        match task.delivery_mode {
            DeliveryMode::Shadow => Err(OrchestratorError::Invalid(
                "shadow tasks cannot publish".into(),
            )),
            DeliveryMode::MergeRequest | DeliveryMode::MergeRequestWithAutomerge => {
                // Check every previous proposal before updating any of them. Publication across
                // forges is not atomic, but an already-known conflict must not cause a partial
                // revision. Repeat the checks immediately before each individual push below.
                for mr in self.db.list_merge_requests(&task.id)? {
                    let resolved = &policy.repositories[&mr.repository_id];
                    if !self.check_proposal_revision(task, attempt, resolved, &mr)? {
                        return Ok(());
                    }
                }
                // The same goes for a target that moved in a way the changes conflict with.
                if changed.len() > 1 {
                    for collection in &changed {
                        let id = collection.id.as_str();
                        if self.manual_plan(task, attempt, id)?.is_none() {
                            self.rebase_in_cache(&policy.repositories[id], collection)?;
                        }
                    }
                }
                for collection in &changed {
                    let protected = protected.contains(collection.id.as_str());
                    if !self.publish_merge_request(
                        task, attempt, &policy, result, collection, protected,
                    )? {
                        return Ok(());
                    }
                }
                if task.state != TaskState::AwaitingReview {
                    self.db
                        .set_task_state(&task.id, TaskState::AwaitingReview, "orchestrator")?;
                }
                Ok(())
            }
            DeliveryMode::DirectPushFastForward => {
                let [collection] = changed.as_slice() else {
                    return self.needs_human(
                        task,
                        attempt,
                        "direct push requires exactly one changed repository",
                    );
                };
                self.direct_push(task, attempt, &policy, result, collection)
            }
        }
    }

    /// Heads this task planned to push. A crash can leave one on the forge without a receipt.
    fn planned_manual_heads(&self, task_id: &str) -> Result<BTreeSet<String>> {
        Ok(self
            .db
            .list_events(task_id)?
            .iter()
            .filter(|event| event.kind == "manual_publication.planned")
            .filter_map(|event| event.payload["head"].as_str().map(str::to_owned))
            .collect())
    }

    fn manual_plan(
        &self,
        task: &Task,
        attempt: &Attempt,
        repository: &str,
    ) -> Result<Option<ManualPlan>> {
        Ok(self
            .db
            .list_events(&task.id)?
            .iter()
            .rev()
            .filter(|event| {
                event.kind == "manual_publication.planned"
                    && event.attempt_id.as_deref() == Some(&attempt.id)
                    && event.payload["repository"] == repository
            })
            .find_map(|event| {
                let field = |name: &str| event.payload[name].as_str().map(str::to_owned);
                Some(ManualPlan {
                    head: CommitSha(field("head")?),
                    cache_ref: field("cache_ref")?,
                    base: field("base"),
                })
            }))
    }

    /// Re-creates the series on the current target. Recorded before any push, so that a retry
    /// reuses the same commits and recognizes them. Commits that the proposal branch does not
    /// hold are planned anew once the target moved: the forge may refuse outdated ones.
    fn plan_manual_publication(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        resolved: &ResolvedRepository,
        collection: &RepositoryCollection,
        previous: Option<ManualPlan>,
    ) -> Result<(CommitSha, String)> {
        if let Some(plan) = previous {
            let forge = self.forge(&resolved.forge)?;
            let pushed = forge
                .branch_head_optional(&resolved.remote, &source_branch(&task.id))?
                .is_some_and(|head| head == plan.head);
            let base = plan
                .base
                .as_deref()
                .unwrap_or(collection.base_commit.as_str());
            if pushed
                || forge
                    .branch_head(&resolved.remote, &resolved.branch)?
                    .as_str()
                    == base
            {
                // An interrupted later plan may have left the ref at commits it did not record.
                let head = Oid::from_str(plan.head.as_str())
                    .map_err(|e| OrchestratorError::Invalid(e.to_string()))?;
                self.cache(&resolved.forge, &resolved.remote)?.set_ref(
                    &plan.cache_ref,
                    head,
                    "publish planned",
                )?;
                return Ok((plan.head, plan.cache_ref));
            }
        }
        let (base, head) = self.rebase_in_cache(resolved, collection)?;
        let cache_ref = publish_ref(&attempt.id, collection);
        self.cache(&resolved.forge, &resolved.remote)?.set_ref(
            &cache_ref,
            head,
            "publish rebased",
        )?;
        let head = CommitSha(head.to_string());
        self.db.record_event(
            Some(&task.id),
            Some(&attempt.id),
            "orchestrator",
            "manual_publication.planned",
            serde_json::json!({"repository": collection.id, "base": base.to_string(), "head": head, "cache_ref": cache_ref}),
        )?;
        Ok((head, cache_ref))
    }

    /// Remember a proposal's text before replacing it, so that a retry replaces only that text and
    /// never what someone wrote since.
    pub(crate) fn plan_proposal_update(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        repository: &str,
        info: &MergeRequestInfo,
    ) -> Result<()> {
        let planned = self.db.list_events(&task.id)?.into_iter().find(|event| {
            event.kind == "merge_request.update_planned"
                && event.attempt_id.as_deref() == Some(&attempt.id)
                && event.payload["repository"] == repository
                && event.payload["number"] == info.number
        });
        match planned {
            Some(event)
                if event.payload["title"] == info.title.as_str()
                    && event.payload["body"] == info.body.as_str() =>
            {
                Ok(())
            }
            Some(_) => Err(OrchestratorError::Invalid(format!(
                "{repository}: the proposal was edited while its update waited; not rewriting"
            ))),
            None => {
                self.db.record_event(
                    Some(&task.id),
                    Some(&attempt.id),
                    "orchestrator",
                    "merge_request.update_planned",
                    serde_json::json!({"repository": repository, "number": info.number, "title": info.title, "body": info.body}),
                )?;
                Ok(())
            }
        }
    }

    /// Whether this attempt already published its series for a repository at `head`.
    fn published_by_attempt(
        &self,
        task: &Task,
        attempt: &Attempt,
        repository: &str,
        head: &str,
    ) -> Result<bool> {
        Ok(self.db.list_events(&task.id)?.iter().any(|event| {
            event.kind == "merge_request.published"
                && event.attempt_id.as_deref() == Some(&attempt.id)
                && event.payload["repository"] == repository
                && event.payload["head"] == head
        }))
    }

    fn check_proposal_revision(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        resolved: &ResolvedRepository,
        mr: &PublishedMergeRequest,
    ) -> Result<bool> {
        let forge = self.forge(&resolved.forge)?;
        let info = forge.get_merge_request(&resolved.remote, mr.number)?;
        if info.state == ForgeMrState::Merged
            && info.head_commit.as_str() == mr.head_commit
            && self.published_by_attempt(task, attempt, &mr.repository_id, &mr.head_commit)?
        {
            // Merged between two tries of the same delivery; only the others remain.
            return Ok(true);
        }
        if task.kind == TaskKind::Improvement && info.state == ForgeMrState::Merged {
            // A person merged the fix while it was revised: the merge counts like any other
            // observed one, and the revision has nothing left to publish.
            self.record_fix_merged(task, Some(&attempt.id), mr)?;
            return Ok(false);
        }
        let reason = if info.state != ForgeMrState::Open {
            Some("proposal was closed or merged; not rewriting")
        } else if info.source_branch != source_branch(&task.id)
            || info.target_branch != resolved.branch
        {
            Some("proposal branches differ from the recorded task; not rewriting")
        } else {
            let actual = forge.branch_head(&resolved.remote, &mr.source_branch)?;
            let known = self.planned_manual_heads(&task.id)?;
            if actual.as_str() != mr.head_commit && !known.contains(actual.as_str()) {
                Some("proposal branch was changed by someone else; not rewriting")
            } else {
                None
            }
        };
        if let Some(reason) = reason {
            self.needs_human(task, attempt, &format!("{}: {reason}", mr.repository_id))?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Returns false when publication was withheld and the task was routed to a human.
    fn publish_merge_request(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        policy: &ResolvedProjectPolicy,
        result: &AgentResult,
        collection: &RepositoryCollection,
        protected: bool,
    ) -> Result<bool> {
        let resolved = policy.repositories[collection.id.as_str()].clone();
        self.require_repository_write_with_github(&resolved, allows_github(policy))?;
        let branch = source_branch(&task.id);
        let mut existing = self
            .db
            .get_merge_request(&task.id, collection.id.as_str())?;
        // A fix PR an earlier try created without learning so may have been merged or closed
        // since: that decides the fix, as for any observed fix PR.
        if existing.is_none() && task.kind == TaskKind::Improvement {
            match self.recover_lost_fix_creation(task, attempt, collection.id.as_str())? {
                crate::fix_tasks::LostCreation::None => {}
                crate::fix_tasks::LostCreation::Open(mr) => existing = Some(mr),
                crate::fix_tasks::LostCreation::Decided => return Ok(false),
            }
        }

        if let Some(mr) = &existing
            && !self.check_proposal_revision(task, attempt, &resolved, mr)?
        {
            return Ok(false);
        }

        let plan = self.manual_plan(task, attempt, collection.id.as_str())?;
        let planned_before = plan.is_some();
        // Delivery of another repository failed after this one was published, which was checked
        // above. Its proposal belongs to its reviewers now, including its title and description.
        if let Some(plan) = &plan
            && self.published_by_attempt(
                task,
                attempt,
                collection.id.as_str(),
                plan.head.as_str(),
            )?
        {
            return Ok(true);
        }
        // An earlier try may have created the proposal without learning so. If someone merged or
        // closed it since, pushing again would recreate what they already decided on.
        if planned_before && existing.is_none() {
            let decided = self
                .forge(&resolved.forge)?
                .proposals_for_branch(&resolved.remote, &branch)?
                .iter()
                .any(|info| info.state != ForgeMrState::Open);
            if decided {
                return Err(OrchestratorError::Invalid(format!(
                    "{}: the proposal from an interrupted publication was already merged or closed",
                    collection.id
                )));
            }
        }
        let (new_head, publish_ref) =
            self.plan_manual_publication(task, attempt, &resolved, collection, plan)?;
        let (title, body) = match &policy.improvement_fix {
            Some(fix) => (
                crate::fix_tasks::fix_title(fix),
                crate::fix_tasks::fix_body(fix, task, attempt, result, &resolved),
            ),
            None => (
                collection
                    .series
                    .as_ref()
                    .and_then(|s| s.commits.first())
                    .and_then(|c| c.message.lines().next())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("ArtiDezi: {}", task.id)),
                render_body(task, attempt, result, collection),
            ),
        };
        // Forges may normalize line ends, and Forgejo marks drafts in the title.
        let unchanged = |info: &MergeRequestInfo| {
            let live = info
                .title
                .strip_prefix("WIP: ")
                .filter(|_| policy.draft_merge_requests)
                .unwrap_or(&info.title);
            live == title && info.body.replace("\r\n", "\n").trim_end() == body.trim_end()
        };
        // Before the first effect, so that a retry recognizes what someone wrote while it waited.
        if let Some(mr) = &existing {
            let info = self
                .forge(&resolved.forge)?
                .get_merge_request(&resolved.remote, mr.number)?;
            if !unchanged(&info) {
                self.plan_proposal_update(task, attempt, collection.id.as_str(), &info)?;
            }
        }
        let remote_head = self
            .forge(&resolved.forge)?
            .branch_head_optional(&resolved.remote, &branch)?;
        if remote_head.as_ref() != Some(&new_head) {
            let known = self.planned_manual_heads(&task.id)?;
            let expected_head = match &remote_head {
                None => Oid::ZERO_SHA1,
                Some(head)
                    if known.contains(head.as_str())
                        || existing.as_ref().is_some_and(|mr| mr.head_commit == head.0) =>
                {
                    Oid::from_str(head.as_str())
                        .map_err(|e| OrchestratorError::Invalid(e.to_string()))?
                }
                Some(_) => {
                    self.needs_human(
                        task,
                        attempt,
                        &format!(
                            "{}: proposal branch was changed by someone else; not rewriting",
                            collection.id
                        ),
                    )?;
                    return Ok(false);
                }
            };
            self.push_with_github(
                &resolved,
                &format!("+{publish_ref}:refs/heads/{branch}"),
                expected_head,
                allows_github(policy),
                protected,
            )?;
        }

        let info: MergeRequestInfo = {
            let forge = self.forge(&resolved.forge)?;
            match &existing {
                Some(mr) => {
                    let info = forge.get_merge_request(&resolved.remote, mr.number)?;
                    if unchanged(&info) {
                        info
                    } else {
                        self.plan_proposal_update(task, attempt, collection.id.as_str(), &info)?;
                        let forge = self.forge(&resolved.forge)?;
                        forge.update_merge_request(&resolved.remote, mr.number, &title, &body)?;
                        forge.get_merge_request(&resolved.remote, mr.number)?
                    }
                }
                None => {
                    let open: Vec<_> = forge
                        .proposals_for_branch(&resolved.remote, &branch)?
                        .into_iter()
                        .filter(|info| info.state == ForgeMrState::Open)
                        .collect();
                    match open.as_slice() {
                        [] => forge.create_merge_request(
                            &resolved.remote,
                            &NewMergeRequest {
                                title,
                                body,
                                source_branch: branch.clone(),
                                target_branch: resolved.branch.clone(),
                                draft: policy.draft_merge_requests,
                            },
                        )?,
                        [info]
                            if info.author_login
                                == self.config.forges[&resolved.forge].bot_login
                                && unchanged(info) =>
                        {
                            info.clone()
                        }
                        [info]
                            if info.author_login
                                == self.config.forges[&resolved.forge].bot_login =>
                        {
                            if planned_before {
                                return Err(OrchestratorError::Invalid(format!(
                                    "{}: the proposal was edited before its publication was confirmed; not rewriting",
                                    collection.id
                                )));
                            }
                            self.plan_proposal_update(task, attempt, collection.id.as_str(), info)?;
                            let forge = self.forge(&resolved.forge)?;
                            forge.update_merge_request(
                                &resolved.remote,
                                info.number,
                                &title,
                                &body,
                            )?;
                            forge.get_merge_request(&resolved.remote, info.number)?
                        }
                        _ => {
                            return Err(OrchestratorError::Invalid(format!(
                                "{}: another proposal already uses branch {branch}",
                                collection.id
                            )));
                        }
                    }
                }
            }
        };
        self.db.upsert_merge_request(&PublishedMergeRequest {
            task_id: task.id.clone(),
            repository_id: collection.id.to_string(),
            forge: resolved.forge.clone(),
            number: info.number,
            url: info.url.clone(),
            source_branch: branch,
            head_commit: new_head.0.clone(),
            state: MergeRequestState::Open,
            updated_at: Timestamp::now(),
        })?;
        self.db.record_event(
            Some(&task.id),
            Some(&attempt.id),
            "orchestrator",
            "merge_request.published",
            serde_json::json!({"repository": collection.id, "number": info.number, "url": info.url, "head": new_head, "revision": existing.is_some()}),
        )?;
        Ok(true)
    }

    fn direct_push(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        policy: &ResolvedProjectPolicy,
        result: &AgentResult,
        collection: &RepositoryCollection,
    ) -> Result<()> {
        let resolved = policy.repositories[collection.id.as_str()].clone();
        let actual = self
            .forge(&resolved.forge)?
            .branch_head(&resolved.remote, &resolved.branch)?;
        if actual != collection.base_commit {
            return self.needs_human(
                task,
                attempt,
                "target branch moved since the task base was recorded; not pushing",
            );
        }
        let (new_head, publish_ref) = self.recreate_in_cache(&resolved, collection, &attempt.id)?;
        self.push(
            &resolved,
            &format!("{publish_ref}:refs/heads/{}", resolved.branch),
            Oid::from_str(collection.base_commit.as_str())
                .map_err(|e| OrchestratorError::Invalid(e.to_string()))?,
        )?;
        self.db.record_event(
            Some(&task.id),
            Some(&attempt.id),
            "orchestrator",
            "branch.pushed",
            serde_json::json!({"repository": collection.id, "branch": resolved.branch, "head": new_head}),
        )?;
        self.create_tag_if_proposed(attempt, &resolved, result, collection, &new_head, false)?;
        self.db
            .set_task_state(&task.id, TaskState::Done, "orchestrator")?;
        Ok(())
    }

    fn create_tag_if_proposed(
        &mut self,
        attempt: &Attempt,
        resolved: &ResolvedRepository,
        result: &AgentResult,
        collection: &RepositoryCollection,
        commit: &CommitSha,
        allow_github: bool,
    ) -> Result<()> {
        let Some(tag) = tag_proposal_for(result, collection) else {
            return Ok(());
        };
        let already_recorded = self.db.list_events(&attempt.task_id)?.iter().any(|event| {
            event.kind == "tag.created"
                && event.payload["repository"] == collection.id.as_str()
                && event.payload["tag"] == tag.as_str()
        });
        if already_recorded {
            return Ok(());
        }
        self.require_repository_write_with_github(resolved, allow_github)?;
        let forge = self.forge(&resolved.forge)?;
        match forge.tag_commit(&resolved.remote, &tag)? {
            None => forge.create_tag(&resolved.remote, &tag, commit)?,
            Some(existing) if &existing == commit => {}
            Some(existing) => {
                return Err(OrchestratorError::Invalid(format!(
                    "tag {tag} already points at {existing}, not {commit}"
                )));
            }
        }
        self.db.record_event(
            Some(&attempt.task_id),
            Some(&attempt.id),
            "orchestrator",
            "tag.created",
            serde_json::json!({"repository": collection.id, "tag": tag, "commit": commit}),
        )?;
        Ok(())
    }

    /// Checks published merge requests against the forge: records merges, performs automerge when
    /// the task allows it and checks are green, and creates approved tags.
    pub fn reconcile_task(&mut self, task_id: &str) -> Result<TaskState> {
        let task = self.db.get_task(task_id)?;
        if task.state == TaskState::WaitingForCi {
            return self.resume_source_ci(&task, Timestamp::now());
        }
        if task.state != TaskState::AwaitingReview {
            return Ok(task.state);
        }
        let policy = policy_of(&task)?;
        if task.kind == TaskKind::Improvement {
            return self.reconcile_fix_task(&task);
        }
        if task.kind == TaskKind::PullRequest && task.delivery_mode == DeliveryMode::MergeRequest {
            return self.reconcile_source_task(&task, &policy);
        } else {
            self.require_policy_writes(&policy)?;
        }
        if task.delivery_mode == DeliveryMode::Shadow {
            return Err(OrchestratorError::Invalid(
                "dry-run tasks cannot reconcile publication".into(),
            ));
        }
        let Some(attempt) = self.db.latest_attempt(task_id)? else {
            return Ok(task.state);
        };
        let result: Option<AgentResult> = attempt
            .result
            .as_ref()
            .and_then(|r| self.artifacts.get_json(r).ok());
        let record: Option<AttemptRecord> = attempt
            .attempt_record
            .as_ref()
            .and_then(|r| self.artifacts.get_json(r).ok());
        let collection_for = |repository_id: &str| -> Option<RepositoryCollection> {
            record.as_ref().and_then(|r| {
                r.repositories
                    .iter()
                    .find(|c| c.id.as_str() == repository_id)
                    .cloned()
            })
        };

        let mut all_merged = true;
        for mut mr in self.db.list_merge_requests(task_id)? {
            let resolved = policy.repositories[mr.repository_id.as_str()].clone();
            let info = self
                .forge(&resolved.forge)?
                .get_merge_request(&resolved.remote, mr.number)?;
            match info.state {
                ForgeMrState::Merged => {
                    if mr.state != MergeRequestState::Merged {
                        mr.state = MergeRequestState::Merged;
                        mr.updated_at = Timestamp::now();
                        self.db.upsert_merge_request(&mr)?;
                    }
                    self.cleanup_proposal_branch(
                        &task,
                        Some(&attempt.id),
                        &policy,
                        &mr,
                        Timestamp::now(),
                    );
                    // Runs on every pass until recorded, so a failed tag is retried.
                    if let (Some(result), Some(collection)) =
                        (&result, collection_for(&mr.repository_id))
                        && tag_proposal_for(result, &collection).is_some()
                    {
                        let commit = info.merge_commit.as_ref().ok_or_else(|| {
                            OrchestratorError::Invalid(format!(
                                "forge reported no merge commit for {} #{}",
                                mr.repository_id, mr.number
                            ))
                        })?;
                        self.create_tag_if_proposed(
                            &attempt,
                            &resolved,
                            result,
                            &collection,
                            commit,
                            policy.effects.allow_manual_github_publication,
                        )?;
                    }
                }
                ForgeMrState::Closed => {
                    mr.state = MergeRequestState::Closed;
                    mr.updated_at = Timestamp::now();
                    self.db.upsert_merge_request(&mr)?;
                    self.db
                        .set_task_state(task_id, TaskState::Closed, "forge")?;
                    return Ok(TaskState::Closed);
                }
                ForgeMrState::Open => {
                    let automerge = task.delivery_mode == DeliveryMode::MergeRequestWithAutomerge
                        && info.checks == ChecksState::Success
                        && info.head_commit.as_str() == mr.head_commit;
                    if !automerge {
                        all_merged = false;
                        continue;
                    }
                    let merged = self.forge(&resolved.forge)?.merge(
                        &resolved.remote,
                        mr.number,
                        &info.head_commit,
                        MergeMethod::Rebase,
                    )?;
                    mr.state = MergeRequestState::Merged;
                    mr.updated_at = Timestamp::now();
                    self.db.upsert_merge_request(&mr)?;
                    self.db.record_event(
                        Some(task_id),
                        Some(&attempt.id),
                        "orchestrator",
                        "merge_request.automerged",
                        serde_json::json!({"repository": mr.repository_id, "number": mr.number, "commit": merged}),
                    )?;
                    self.cleanup_proposal_branch(
                        &task,
                        Some(&attempt.id),
                        &policy,
                        &mr,
                        Timestamp::now(),
                    );
                    if let (Some(result), Some(collection)) =
                        (&result, collection_for(&mr.repository_id))
                    {
                        self.create_tag_if_proposed(
                            &attempt,
                            &resolved,
                            result,
                            &collection,
                            &merged,
                            policy.effects.allow_manual_github_publication,
                        )?;
                    }
                }
            }
        }
        let merge_requests = self.db.list_merge_requests(task_id)?;
        if all_merged
            && !merge_requests.is_empty()
            && merge_requests
                .iter()
                .all(|m| m.state == MergeRequestState::Merged)
        {
            self.db
                .set_task_state(task_id, TaskState::Done, "orchestrator")?;
            return Ok(TaskState::Done);
        }
        Ok(TaskState::AwaitingReview)
    }
}
