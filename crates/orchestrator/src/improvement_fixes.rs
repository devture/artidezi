// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! The forge side of fixing improvement issues, in the [`ImprovementReporter`]'s passes and under
//! its rules: every request on the improvement lane and within the pass's deadline, every row
//! reread and changed only from the state it was read in.
//!
//! Once per discovery interval of each project, the pass decides for the assessments whose fix
//! rows wait whether the assessed change's delivery has settled (read-only, since terminal tasks
//! are not reconciled anywhere else).
//!
//! [`ImprovementReporter`]: crate::ImprovementReporter

use std::collections::BTreeSet;

use artidezi_config::ResolvedProjectPolicy;
use artidezi_contract::time::{SignedDuration, Timestamp};
use artidezi_forge::MergeRequestState as RemoteState;
use artidezi_store::model::*;

use crate::improvement_issues::{OUT_OF_TIME, Pass};
use crate::{OrchestratorError, Result};

/// How often a project's rows are checked when its discovery names no interval.
const DEFAULT_CHECK_SECONDS: u32 = 300;

/// Where an assessed change's delivery stands.
enum Delivery {
    /// An adaptation proposal may still be open, or the source is open and nothing merged.
    Unsettled,
    Settled(FixGate, serde_json::Value),
}

fn invalid(message: impl Into<String>) -> OrchestratorError {
    OrchestratorError::Invalid(message.into())
}

impl Pass<'_> {
    /// The fix checks of every project whose discovery interval has passed since its last check.
    /// A project whose checks were cut short by the deadline is checked again by the next pass.
    pub(crate) fn check_fixes(&self, now: Timestamp, errors: &mut Vec<String>) -> Result<()> {
        let db = &self.state.db;
        let mut projects: BTreeSet<String> = BTreeSet::new();
        for task_id in db.unsettled_fix_tasks()? {
            projects.insert(db.get_task(&task_id)?.project);
        }
        for project in projects {
            if self.deadline.passed() {
                errors.push(OUT_OF_TIME.into());
                return Ok(());
            }
            if !self.project_due(&project, now) {
                continue;
            }
            self.settle_delivery_gates(&project, now, errors)?;
            if self.deadline.passed() {
                errors.push(OUT_OF_TIME.into());
                return Ok(());
            }
            self.checked
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(project, now);
        }
        Ok(())
    }

    fn project_due(&self, project: &str, now: Timestamp) -> bool {
        let interval = self
            .state
            .config
            .projects
            .get(project)
            .and_then(|project| project.pull_requests.as_ref())
            .map_or(DEFAULT_CHECK_SECONDS, |discovery| {
                discovery.poll_interval_seconds
            });
        self.checked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(project)
            .is_none_or(|last| {
                now.duration_since(*last) >= SignedDuration::from_secs(i64::from(interval))
                    || now < *last
            })
    }

    /// Settles the delivery gate of each of the project's assessments whose fix rows wait for it.
    fn settle_delivery_gates(
        &self,
        project: &str,
        now: Timestamp,
        errors: &mut Vec<String>,
    ) -> Result<()> {
        let db = &self.state.db;
        for task_id in db.unsettled_fix_tasks()? {
            if self.deadline.passed() {
                return Ok(());
            }
            let task = db.get_task(&task_id)?;
            if task.project != project {
                continue;
            }
            match self.delivery(&task) {
                Ok(Delivery::Settled(gate, payload)) => {
                    db.settle_fix_gate(&task.id, gate, payload, now)?;
                }
                Ok(Delivery::Unsettled) => {}
                Err(error @ OrchestratorError::Store(_)) => return Err(error),
                // A failed or incomplete read leaves the gate unsettled until a later check.
                Err(error) => errors.push(format!("delivery of {}: {error}", task.id)),
            }
        }
        Ok(())
    }

    /// Whether the assessed change's delivery settled: none of the task's adaptation proposals is
    /// open, and one of them merged or the source closed. Read-only: recorded proposals, plans
    /// without a receipt (by their branch) and the source, on the improvement lane.
    fn delivery(&self, task: &Task) -> Result<Delivery> {
        let policy: ResolvedProjectPolicy =
            serde_json::from_str(&task.policy_snapshot).map_err(|e| invalid(e.to_string()))?;
        let source = policy
            .source_pull_request
            .as_ref()
            .ok_or_else(|| invalid("the assessment has no source"))?;
        let repository = |id: &str| {
            policy
                .repositories
                .get(id)
                .ok_or_else(|| invalid(format!("repository {id} is not in the task's policy")))
        };
        let source_repository = repository(&source.repository_id)?;
        let pull = self
            .client(&source_repository.forge)?
            .get_merge_request(&source_repository.remote, source.number)?;
        let mut proposals = Vec::new();
        let recorded = self.state.db.list_merge_requests(&task.id)?;
        for mr in &recorded {
            let repo = repository(&mr.repository_id)?;
            let info = self
                .client(&repo.forge)?
                .get_merge_request(&repo.remote, mr.number)?;
            proposals.push((mr.repository_id.clone(), Some(mr.number), info.state));
        }
        // A plan without a receipt may stand for a proposal whose creation response was lost:
        // it counts as open until its branch shows no open proposal.
        let mut plans = BTreeSet::new();
        for event in self.state.db.list_events(&task.id)? {
            if event.kind != "publication.planned" {
                continue;
            }
            let (Some(id), Some(branch)) = (
                event.payload["repository"].as_str(),
                event.payload["branch"].as_str(),
            ) else {
                continue;
            };
            if recorded
                .iter()
                .any(|mr| mr.repository_id == id && mr.source_branch == branch)
            {
                continue;
            }
            plans.insert((id.to_owned(), branch.to_owned()));
        }
        for (id, branch) in plans {
            let repo = repository(&id)?;
            let found = self
                .client(&repo.forge)?
                .proposals_for_branch(&repo.remote, &branch)?;
            let state = if found.iter().any(|info| info.state == RemoteState::Open) {
                RemoteState::Open
            } else if found.iter().any(|info| info.state == RemoteState::Merged) {
                RemoteState::Merged
            } else {
                RemoteState::Closed
            };
            proposals.push((id, None, state));
        }
        let name = |state: RemoteState| match state {
            RemoteState::Open => "open",
            RemoteState::Merged => "merged",
            RemoteState::Closed => "closed",
        };
        if proposals
            .iter()
            .any(|(_, _, state)| *state == RemoteState::Open)
        {
            return Ok(Delivery::Unsettled);
        }
        let adaptation_merged = proposals
            .iter()
            .any(|(_, _, state)| *state == RemoteState::Merged);
        let gate = if adaptation_merged || pull.state == RemoteState::Merged {
            FixGate::Landed
        } else if pull.state == RemoteState::Closed {
            FixGate::NotLanded
        } else {
            return Ok(Delivery::Unsettled);
        };
        Ok(Delivery::Settled(
            gate,
            serde_json::json!({
                "source": name(pull.state),
                "proposals": proposals.iter().map(|(id, number, state)| serde_json::json!({
                    "repository": id, "number": number, "state": name(*state),
                })).collect::<Vec<_>>(),
            }),
        ))
    }
}
