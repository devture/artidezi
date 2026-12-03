// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Improvement findings: the snapshot of existing issues frozen into an assessment's job, and
//! processing of findings documents. Processing works only from stored rows, so a restart
//! continues where it stopped, and never affects the verdict or writes to a forge.

use std::collections::VecDeque;

use artidezi_config::ResolvedProjectPolicy;
use artidezi_config::model::DeliveryMode;
use artidezi_contract::common::{Outcome, RepositoryAccess, RepositoryId};
use artidezi_contract::improvements::{
    Finding, IssueSnapshot, SNAPSHOT_AUTHOR_MAX_BYTES, SNAPSHOT_MAX_BODY_BYTES,
    SNAPSHOT_MAX_ISSUES_PER_REPOSITORY, SNAPSHOT_MAX_TOTAL_BYTES, SNAPSHOT_TITLE_MAX_BYTES,
    SnapshotIssue, SnapshotRepository, decode_improvements, validate_improvements,
};
use artidezi_contract::time::{SignedDuration, Timestamp};
use artidezi_forge::{ForgeError, RetryCause};
use artidezi_store::model::*;

use crate::improvement_issues::{OUT_OF_TIME, Pass};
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

/// The start of every marker ArtiDezi puts on its improvement issues and comments.
pub(crate) const MARKER_PREFIX: &str = "<!-- artidezi:improvement:";

/// The improvement marker of a body ArtiDezi wrote: its last line, on its own. Markers anywhere
/// else are never ArtiDezi's, since the text it renders around them cannot carry one.
pub(crate) fn standalone_marker(body: &str) -> Option<&str> {
    let last = body.trim_end().rsplit('\n').next()?.trim();
    (last.starts_with(MARKER_PREFIX) && last.ends_with(" -->")).then_some(last)
}

/// At most `limit` bytes of `text`, cut at a character boundary, and whether it was cut.
fn prefix(text: &str, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text.to_owned(), false);
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

fn snapshot_issue(issue: artidezi_forge::Issue, bot_login: &str) -> SnapshotIssue {
    let opened_by_artidezi = issue.author.login.eq_ignore_ascii_case(bot_login)
        && standalone_marker(&issue.body).is_some();
    let (body, body_truncated) = prefix(&issue.body, SNAPSHOT_MAX_BODY_BYTES);
    SnapshotIssue {
        number: issue.number,
        title: prefix(&issue.title, SNAPSHOT_TITLE_MAX_BYTES).0,
        author: prefix(&issue.author.login, SNAPSHOT_AUTHOR_MAX_BYTES).0,
        opened_by_artidezi,
        body,
        body_truncated,
    }
}

fn serialized_len<T: serde::Serialize>(value: &T) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

/// A repository's listed issues, newest first, and how many open labelled issues the listing
/// already left out.
pub(crate) struct Listing {
    pub(crate) issues: Vec<SnapshotIssue>,
    pub(crate) omitted: u32,
}

/// A cached listing that task preparation may use: complete, by the same bot and no older than
/// [`SNAPSHOT_MAX_AGE`].
fn current_listing(
    id: &RepositoryId,
    cached: Option<ImprovementIssueSnapshot>,
    bot_login: &str,
    now: Timestamp,
) -> std::result::Result<Listing, String> {
    let Some(cached) = cached else {
        return Err(format!("the issue listing of {id} was not taken yet"));
    };
    let failure = cached
        .failure
        .as_deref()
        .map(|failure| format!(" (the last listing failed: {failure})"))
        .unwrap_or_default();
    let (Some(issues), Some(listed_at)) = (cached.issues, cached.listed_at) else {
        return Err(format!("the issue listing of {id} failed{failure}"));
    };
    if listed_at > now || now.duration_since(listed_at) > SNAPSHOT_MAX_AGE {
        return Err(format!(
            "the issue listing of {id} is out of date (listed at {listed_at}){failure}"
        ));
    }
    if !cached.bot_login.eq_ignore_ascii_case(bot_login) {
        return Err(format!(
            "the issue listing of {id} was taken for another bot login"
        ));
    }
    Ok(Listing {
        issues,
        omitted: cached.omitted,
    })
}

/// A complete listing of a label's open issues, as the reporting job caches it: newest first, at
/// most [`SNAPSHOT_MAX_ISSUES_PER_REPOSITORY`] issues, each cut to the snapshot limits.
pub(crate) fn cached_listing(mut issues: Vec<artidezi_forge::Issue>, bot_login: &str) -> Listing {
    issues.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then(b.number.cmp(&a.number))
    });
    let omitted = issues
        .len()
        .saturating_sub(SNAPSHOT_MAX_ISSUES_PER_REPOSITORY) as u32;
    Listing {
        issues: issues
            .into_iter()
            .take(SNAPSHOT_MAX_ISSUES_PER_REPOSITORY)
            .map(|issue| snapshot_issue(issue, bot_login))
            .collect(),
        omitted,
    }
}

/// Bounds listed issues (newest first per repository) to the snapshot limits. Repositories take
/// turns, so one with many issues cannot crowd out the others; each keeps its newest issues and
/// counts the rest as omitted, with those its listing already left out.
pub(crate) fn bound_snapshot(listed: Vec<(RepositoryId, Listing)>) -> IssueSnapshot {
    let mut snapshot = IssueSnapshot {
        repositories: listed
            .iter()
            .map(|(id, listing)| SnapshotRepository {
                id: id.clone(),
                issues: Vec::new(),
                omitted: listing.issues.len() as u32 + listing.omitted,
            })
            .collect(),
    };
    let mut queues: Vec<VecDeque<SnapshotIssue>> = listed
        .into_iter()
        .map(|(_, Listing { issues, .. })| {
            issues
                .into_iter()
                .take(SNAPSHOT_MAX_ISSUES_PER_REPOSITORY)
                .collect()
        })
        .collect();
    let mut size = serialized_len(&snapshot);
    loop {
        let mut added = false;
        for (repository, queue) in snapshot.repositories.iter_mut().zip(&mut queues) {
            let Some(issue) = queue.pop_front() else {
                continue;
            };
            // The separating comma; fewer omitted digits only make the estimate larger.
            let cost = serialized_len(&issue) + 1;
            if size + cost > SNAPSHOT_MAX_TOTAL_BYTES {
                queue.clear();
                continue;
            }
            size += cost;
            repository.issues.push(issue);
            repository.omitted -= 1;
            added = true;
        }
        if !added {
            break;
        }
    }
    while serialized_len(&snapshot) > SNAPSHOT_MAX_TOTAL_BYTES {
        let Some(repository) = snapshot
            .repositories
            .iter_mut()
            .max_by_key(|r| r.issues.len())
            .filter(|r| !r.issues.is_empty())
        else {
            break;
        };
        repository.issues.pop();
        repository.omitted += 1;
    }
    snapshot
}

/// How old a cached issue listing may be for task preparation to freeze it into a job. An older
/// one leaves the job without improvements, as a failed listing would.
pub(crate) const SNAPSHOT_MAX_AGE: SignedDuration = SignedDuration::from_secs(60 * 60);
/// How often the reporting job lists a repository's labelled issues again at most, unless it
/// opened or closed one there since.
pub(crate) const SNAPSHOT_REFRESH: SignedDuration = SignedDuration::from_secs(5 * 60);

impl Orchestrator {
    /// The label's open issues in each repository that may receive issues, from the reporting
    /// job's cached listings, bounded. Makes no forge request: a missing, failed or too old listing
    /// fails the snapshot with a reason, and the job goes without improvements.
    pub(crate) fn issue_snapshot(
        &self,
        policy: &ResolvedProjectPolicy,
        repositories: &[RepositoryId],
        now: Timestamp,
    ) -> std::result::Result<IssueSnapshot, String> {
        let improvements = policy
            .improvements
            .as_ref()
            .ok_or("the policy has no improvements")?;
        let mut listed = Vec::with_capacity(repositories.len());
        for id in repositories {
            let repository = policy
                .repositories
                .get(id.as_str())
                .ok_or_else(|| format!("repository {id} is not in the task's policy"))?;
            let bot_login = repository
                .forge_bot_login
                .clone()
                .or_else(|| {
                    self.config
                        .forges
                        .get(&repository.forge)
                        .map(|forge| forge.bot_login.clone())
                })
                .unwrap_or_default();
            let cached = self
                .db
                .improvement_issue_snapshot(
                    &repository.forge,
                    &repository.remote,
                    &improvements.label,
                )
                .map_err(|error| format!("the issue listing of {id} cannot be read: {error}"))?;
            listed.push((id.clone(), current_listing(id, cached, &bot_login, now)?));
        }
        Ok(bound_snapshot(listed))
    }

    /// Records on the task why a job that would have offered improvements does not.
    pub(crate) fn record_improvements_not_offered(
        &self,
        task: &Task,
        attempt: &Attempt,
        reason: Option<String>,
    ) -> Result<()> {
        let Some(reason) = reason else {
            return Ok(());
        };
        tracing::warn!(task_id = %task.id, attempt_id = %attempt.id, %reason, "improvements not offered");
        self.db.record_event(
            Some(&task.id),
            Some(&attempt.id),
            "orchestrator",
            "improvement.not_offered",
            serde_json::json!({"reason": reason}),
        )?;
        Ok(())
    }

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
                next_attempt_at: None,
                declined: false,
                fix_task_id: None,
                created_at: now,
                updated_at: now,
                gate: None,
                fix_queued_at: None,
                fixed: false,
                close_comment: None,
                observed_at: None,
                observation: None,
            });
        }
        Ok(FindingsSettlement::Processed(issues))
    }
}

impl Pass<'_> {
    /// Lists the label's open issues again in each repository that may receive issues, for task
    /// preparation to freeze into jobs: when a refresh was requested (after this job opened or
    /// closed an issue there), and otherwise at most every [`SNAPSHOT_REFRESH`]. A failed listing
    /// keeps the last complete one and records why. Listings that configuration no longer asks
    /// for are dropped.
    pub(crate) fn refresh_issue_snapshots(
        &self,
        now: Timestamp,
        errors: &mut Vec<String>,
    ) -> Result<()> {
        let db = &self.state.db;
        let config = &self.state.config;
        let mut wanted: Vec<(String, String, String)> = Vec::new();
        let mut remotes = std::collections::BTreeMap::new();
        for project in config.projects.values() {
            let Some(improvements) = &project.improvements else {
                continue;
            };
            for id in project.improvement_issue_repositories() {
                let repository = &project.repositories[id];
                let key = (
                    repository.forge.clone(),
                    repository.remote.to_lowercase(),
                    improvements.label.clone(),
                );
                if !wanted.contains(&key) {
                    remotes.insert(key.clone(), repository.remote.clone());
                    wanted.push(key);
                }
            }
        }
        db.retain_improvement_issue_snapshots(&wanted)?;
        let mut due = Vec::new();
        for key in wanted {
            let cached = db.improvement_issue_snapshot(&key.0, &key.1, &key.2)?;
            let attempted = cached.as_ref().map(|cached| cached.attempted_at);
            if cached.as_ref().is_none_or(|cached| {
                cached.refresh_due
                    || cached.attempted_at > now
                    || now.duration_since(cached.attempted_at) >= SNAPSHOT_REFRESH
            }) {
                due.push((attempted, key));
            }
        }
        // The least recently listed first, so a short pass never starves a repository.
        due.sort();
        for (_, (forge, remote, label)) in due {
            if self.deadline.passed() {
                errors.push(OUT_OF_TIME.into());
                return Ok(());
            }
            let remote = remotes
                .remove(&(forge.clone(), remote.clone(), label.clone()))
                .unwrap_or(remote);
            let bot_login = config
                .forges
                .get(&forge)
                .map(|forge| forge.bot_login.clone())
                .unwrap_or_default();
            let started = now;
            let listed = self
                .client(&forge)
                .and_then(|client| Ok(client.list_open_issues_with_label(&remote, &label)?));
            let mut snapshot = ImprovementIssueSnapshot {
                forge,
                remote: remote.clone(),
                label,
                bot_login,
                issues: None,
                omitted: 0,
                listed_at: None,
                attempted_at: started,
                failure: None,
                refresh_due: false,
            };
            match listed {
                Ok(issues) => {
                    let listing = cached_listing(issues, &snapshot.bot_login);
                    snapshot.issues = Some(listing.issues);
                    snapshot.omitted = listing.omitted;
                    snapshot.listed_at = Some(started);
                }
                Err(error @ OrchestratorError::Store(_)) => return Err(error),
                // Waiting for a known backoff sent nothing: listed once it ends.
                Err(OrchestratorError::Forge(ForgeError::RetryAfter {
                    cause: RetryCause::Backoff,
                    ..
                })) => continue,
                // Cut short by the pass, which tells nothing about the forge: listed next time.
                Err(error) if self.deadline.passed() => {
                    errors.push(format!("issue listing of {remote}: {error}"));
                    errors.push(OUT_OF_TIME.into());
                    return Ok(());
                }
                Err(error) => {
                    errors.push(format!("issue listing of {remote}: {error}"));
                    snapshot.failure = Some(error.to_string());
                }
            }
            db.store_improvement_issue_snapshot(&snapshot)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(number: u64, body_bytes: usize) -> SnapshotIssue {
        SnapshotIssue {
            number,
            title: format!("Issue {number}"),
            author: "ann".into(),
            opened_by_artidezi: false,
            body: "b".repeat(body_bytes),
            body_truncated: false,
        }
    }

    #[test]
    fn snapshots_keep_the_newest_issues_within_their_bounds() {
        let many: Vec<_> = (0..150).rev().map(|n| issue(n, 10)).collect();
        let snapshot = bound_snapshot(vec![(
            "app".into(),
            Listing {
                issues: many,
                omitted: 0,
            },
        )]);
        let app = &snapshot.repositories[0];
        assert_eq!(app.issues.len(), SNAPSHOT_MAX_ISSUES_PER_REPOSITORY);
        assert_eq!(app.issues[0].number, 149);
        assert_eq!(app.omitted, 50);

        // Large bodies hit the total limit; both repositories still get their newest issues.
        let large = |base: u64| -> Vec<_> {
            (0..40)
                .map(|n| issue(base + n, SNAPSHOT_MAX_BODY_BYTES))
                .collect()
        };
        let listing = |issues| Listing { issues, omitted: 0 };
        let snapshot = bound_snapshot(vec![
            ("app".into(), listing(large(0))),
            ("lib".into(), listing(large(100))),
        ]);
        assert!(serialized_len(&snapshot) <= SNAPSHOT_MAX_TOTAL_BYTES);
        for (repository, first) in snapshot.repositories.iter().zip([0, 100]) {
            assert_eq!(repository.issues[0].number, first);
            assert!(repository.issues.len() >= 10, "{}", repository.issues.len());
            assert_eq!(repository.issues.len() as u32 + repository.omitted, 40);
        }
    }

    #[test]
    fn snapshot_issues_are_cut_and_recognized() {
        let marker = format!("{MARKER_PREFIX}att_1:0 -->");
        let forge_issue = |login: &str, body: String| artidezi_forge::Issue {
            number: 3,
            url: "https://forge.example.org/org/app/issues/3".into(),
            title: "Title".into(),
            body,
            author: artidezi_forge::Actor {
                login: login.into(),
                bot: true,
            },
            labels: vec![],
            state: artidezi_forge::IssueState::Open,
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
        };
        let long = format!("{}é\n\n{marker}", "x".repeat(SNAPSHOT_MAX_BODY_BYTES - 1));
        let own = snapshot_issue(forge_issue("ArtiDezi[bot]", long), "artidezi[bot]");
        assert!(own.opened_by_artidezi);
        assert!(own.body_truncated);
        assert_eq!(own.body.len(), SNAPSHOT_MAX_BODY_BYTES - 1);
        let theirs = snapshot_issue(forge_issue("ann", marker.clone()), "artidezi[bot]");
        assert!(!theirs.opened_by_artidezi);
        let unmarked = snapshot_issue(forge_issue("artidezi[bot]", "Hi".into()), "artidezi[bot]");
        assert!(!unmarked.opened_by_artidezi);
        // Only the marker on its own last line counts.
        let quoted = format!("See `{marker}` there.\n\nMore.");
        let quoted = snapshot_issue(forge_issue("artidezi[bot]", quoted), "artidezi[bot]");
        assert!(!quoted.opened_by_artidezi);
        assert_eq!(
            standalone_marker(&format!("Body\r\n\r\n{marker}\r\n")),
            Some(marker.as_str())
        );
        assert_eq!(standalone_marker(&format!("{marker}\nAfter")), None);
    }
}
