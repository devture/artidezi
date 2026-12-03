// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Processing of improvement findings documents. Works only from stored rows, so a restart
//! continues where it stopped, and never affects the verdict or writes to a forge.

use artidezi_config::ResolvedProjectPolicy;
use artidezi_config::model::DeliveryMode;
use artidezi_contract::common::{Outcome, RepositoryAccess};
use artidezi_contract::improvements::{Finding, decode_improvements, validate_improvements};
use artidezi_contract::time::Timestamp;
use artidezi_store::model::*;

use crate::{Orchestrator, OrchestratorError, Result};

/// Documents settled per maintenance pass.
const FINDINGS_PER_PASS: u32 = 32;
/// Problems named in a rejection reason; the rest are counted.
const REASON_PROBLEMS: usize = 5;

fn rejection(problems: Vec<String>) -> FindingsSettlement {
    let mut reason = problems
        .iter()
        .take(REASON_PROBLEMS)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    if problems.len() > REASON_PROBLEMS {
        reason.push_str(&format!(
            "; and {} more problems",
            problems.len() - REASON_PROBLEMS
        ));
    }
    FindingsSettlement::Rejected(reason)
}

impl Orchestrator {
    /// Decodes and validates pending findings documents and records their findings. Returns
    /// problems that leave a document pending for the next pass.
    pub fn process_improvement_findings_at(&mut self, now: Timestamp) -> Result<Vec<String>> {
        let mut errors = Vec::new();
        for findings in self.db.pending_improvement_findings(FINDINGS_PER_PASS)? {
            match self.settle_findings(&findings) {
                Ok(settlement) => {
                    self.db
                        .settle_improvement_findings(&findings.attempt_id, &settlement, now)?;
                }
                Err(error) => errors.push(format!(
                    "improvement findings of attempt {}: {error}",
                    findings.attempt_id
                )),
            }
        }
        Ok(errors)
    }

    fn settle_findings(&self, findings: &ImprovementFindings) -> Result<FindingsSettlement> {
        let attempt = self.db.get_attempt(&findings.attempt_id)?;
        let task = self.db.get_task(&attempt.task_id)?;
        let job = self.load_job(&attempt)?;
        let Some(section) = &job.improvements else {
            return Ok(rejection(vec!["the job did not offer improvements".into()]));
        };
        match attempt.outcome {
            Some(Outcome::ApproveUntouched | Outcome::Proposal) => {}
            other => {
                let outcome = other.map_or("none".to_owned(), |outcome| {
                    serde_json::to_value(outcome)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_default()
                });
                return Ok(FindingsSettlement::Ignored(format!(
                    "the outcome {outcome} reports no improvements"
                )));
            }
        }
        let Some(artifact) = &findings.document else {
            return Ok(rejection(vec!["no document was received".into()]));
        };
        let bytes = match self.artifacts.get(artifact) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Ok(rejection(vec![format!(
                    "the stored document cannot be read: {error}"
                )]));
            }
        };
        let document = match decode_improvements(&bytes) {
            Ok(document) => document,
            Err(problem) => return Ok(rejection(vec![problem.0])),
        };
        let problems = validate_improvements(section, &document);
        if !problems.is_empty() {
            return Ok(rejection(problems.into_iter().map(|p| p.0).collect()));
        }
        let policy: ResolvedProjectPolicy = serde_json::from_str(&task.policy_snapshot)
            .map_err(|e| OrchestratorError::Invalid(e.to_string()))?;
        let state = if task.delivery_mode == DeliveryMode::Shadow {
            ImprovementIssueState::WouldOpen
        } else {
            ImprovementIssueState::Pending
        };
        let now = Timestamp::now();
        let mut issues = Vec::with_capacity(document.improvements.len());
        for (index, finding) in document.improvements.iter().enumerate() {
            let index = index as u32;
            let Some(repository) = policy.repositories.get(finding.repository().as_str()) else {
                return Ok(rejection(vec![format!(
                    "improvement {index}: repository {} is not in the task's policy",
                    finding.repository()
                )]));
            };
            let (entry, covered_issue, title) = match finding {
                Finding::New(new) => (ImprovementEntry::New, None, Some(new.title.clone())),
                Finding::Covered(covered) => (ImprovementEntry::Covered, Some(covered.issue), None),
            };
            issues.push(ImprovementIssue {
                finding_id: ImprovementIssue::finding_id(&attempt.id, index),
                task_id: task.id.clone(),
                attempt_id: attempt.id.clone(),
                entry_index: index,
                project: task.project.clone(),
                repository_id: finding.repository().to_string(),
                forge: repository.forge.clone(),
                forge_api_base_url: repository.forge_api_base_url.clone(),
                forge_bot_login: repository.forge_bot_login.clone(),
                remote: repository.remote.clone(),
                kind: if repository.access == RepositoryAccess::ReadWrite {
                    ImprovementIssueKind::Fix
                } else {
                    ImprovementIssueKind::ReportOnly
                },
                entry,
                covered_issue,
                title,
                state,
                issue_number: None,
                issue_url: None,
                retry_count: 0,
                declined: false,
                fix_task_id: None,
                created_at: now,
                updated_at: now,
            });
        }
        Ok(FindingsSettlement::Processed(issues))
    }
}
