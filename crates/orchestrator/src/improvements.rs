// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Improvement findings: the snapshot of existing issues frozen into an assessment's job, and
//! processing of findings documents. Processing works only from stored rows, so a restart
//! continues where it stopped, and never affects the verdict or writes to a forge.

use std::collections::{BTreeSet, VecDeque};

use artidezi_config::ResolvedProjectPolicy;
use artidezi_config::model::{
    DeliveryMode, canonical_api_base_url, same_api_base_url, same_bot_login,
};
use artidezi_config::resolve::ResolvedRepository;
use artidezi_contract::common::{Outcome, RepositoryAccess, RepositoryId};
use artidezi_contract::improvements::{
    Finding, IssueSnapshot, SNAPSHOT_AUTHOR_MAX_BYTES, SNAPSHOT_CLOSED_DAYS,
    SNAPSHOT_MAX_BODY_BYTES, SNAPSHOT_MAX_CLOSED_PER_REPOSITORY,
    SNAPSHOT_MAX_ISSUES_PER_REPOSITORY, SNAPSHOT_MAX_OPEN_BYTES, SNAPSHOT_MAX_TOTAL_BYTES,
    SNAPSHOT_TITLE_MAX_BYTES, SnapshotIssue, SnapshotRepository, decode_improvements,
    validate_improvements,
};
use artidezi_contract::time::{SignedDuration, Timestamp};
use artidezi_forge::{ForgeError, RetryCause};
use artidezi_store::model::*;

use crate::improvement_issues::Pass;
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
    let opened_by_artidezi =
        same_bot_login(&issue.author.login, bot_login) && standalone_marker(&issue.body).is_some();
    let (body, body_truncated) = prefix(&issue.body, SNAPSHOT_MAX_BODY_BYTES);
    SnapshotIssue {
        number: issue.number,
        title: prefix(&issue.title, SNAPSHOT_TITLE_MAX_BYTES).0,
        author: prefix(&issue.author.login, SNAPSHOT_AUTHOR_MAX_BYTES).0,
        opened_by_artidezi,
        body,
        body_truncated,
        closed_at: issue.closed_at(),
    }
}

fn serialized_len<T: serde::Serialize>(value: &T) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

/// A repository's listed issues: open ones newest first and closed ones newest closed first, and
/// how many of each the listing already left out.
pub(crate) struct Listing {
    pub(crate) issues: Vec<SnapshotIssue>,
    pub(crate) omitted: u32,
    pub(crate) closed: Vec<SnapshotIssue>,
    pub(crate) closed_omitted: u32,
}

/// The forge instance that issue reads belong to: an issue number, its author and ArtiDezi's
/// ownership mean something only on the instance they were read from.
#[derive(Clone, Debug)]
pub(crate) struct ForgeInstance {
    pub(crate) provider: String,
    /// In its [canonical](artidezi_config::model::canonical_api_base_url) form.
    pub(crate) api_base_url: String,
    pub(crate) bot_login: String,
}

impl ForgeInstance {
    /// The instance a forge is configured with now.
    pub(crate) fn configured(forge: &artidezi_config::model::Forge) -> Self {
        Self {
            provider: forge.provider.as_str().into(),
            api_base_url: canonical_api_base_url(&forge.api_base_url),
            bot_login: forge.bot_login.clone(),
        }
    }

    /// The instance a repository was resolved against. Policies frozen before the API base URL
    /// and bot login were recorded fall back to the forge's current ones.
    pub(crate) fn frozen(
        repository: &ResolvedRepository,
        config: &artidezi_config::Config,
    ) -> Option<Self> {
        let current = config.forges.get(&repository.forge).map(Self::configured);
        Some(Self {
            provider: repository.forge_provider.as_str().into(),
            api_base_url: match &repository.forge_api_base_url {
                Some(url) => canonical_api_base_url(url),
                None => current.as_ref()?.api_base_url.clone(),
            },
            bot_login: match &repository.forge_bot_login {
                Some(login) => login.clone(),
                None => current?.bot_login,
            },
        })
    }

    /// The instance a cached listing was taken from.
    fn of_listing(cached: &ImprovementIssueSnapshot) -> Self {
        Self {
            provider: cached.provider.clone(),
            api_base_url: canonical_api_base_url(&cached.api_base_url),
            bot_login: cached.bot_login.clone(),
        }
    }

    /// Why reads from `self` do not count for `wanted`, if they do not.
    pub(crate) fn mismatch(&self, wanted: &Self) -> Option<&'static str> {
        if self.provider != wanted.provider
            || !same_api_base_url(&self.api_base_url, &wanted.api_base_url)
        {
            Some("another forge instance")
        } else if !same_bot_login(&self.bot_login, &wanted.bot_login) {
            Some("another bot login")
        } else {
            None
        }
    }
}

/// A cached listing that task preparation may use: complete, from the same forge instance and
/// bot, and no older than [`SNAPSHOT_MAX_AGE`].
fn current_listing(
    id: &RepositoryId,
    cached: Option<ImprovementIssueSnapshot>,
    instance: &ForgeInstance,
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
    // Issue numbers and ownership of another instance say nothing about this one.
    if let Some(other) = ForgeInstance::of_listing(&cached).mismatch(instance) {
        return Err(format!("the issue listing of {id} was taken for {other}"));
    }
    let (Some(issues), Some(closed), Some(listed_at)) =
        (cached.issues, cached.closed_issues, cached.listed_at)
    else {
        return Err(format!("the issue listing of {id} failed{failure}"));
    };
    if listed_at > now || now.duration_since(listed_at) > SNAPSHOT_MAX_AGE {
        return Err(format!(
            "the issue listing of {id} is out of date (listed at {listed_at}){failure}"
        ));
    }
    Ok(Listing {
        issues,
        omitted: cached.omitted,
        closed,
        closed_omitted: cached.closed_omitted,
    })
}

/// How long ago a closed issue may have closed to be listed.
pub(crate) const SNAPSHOT_CLOSED_WINDOW: SignedDuration =
    SignedDuration::from_secs(SNAPSHOT_CLOSED_DAYS * 24 * 60 * 60);

/// The issue numbers in `remote` on `forge` that ArtiDezi fixed on `instance`: a fix PR for them
/// merged, so the debt is gone and their closed issues are left out of snapshots. Rows frozen
/// before the API base URL and bot login were recorded count for the current ones.
pub(crate) fn fixed_issue_numbers(
    db: &artidezi_store::Db,
    forge: &str,
    remote: &str,
    instance: &ForgeInstance,
) -> Result<BTreeSet<u64>> {
    Ok(db
        .fixed_improvement_issues(forge, remote)?
        .into_iter()
        .filter(|row| {
            row.forge_api_base_url
                .as_deref()
                .is_none_or(|url| same_api_base_url(url, &instance.api_base_url))
                && row
                    .forge_bot_login
                    .as_deref()
                    .is_none_or(|login| same_bot_login(login, &instance.bot_login))
        })
        .filter_map(|row| row.issue_number)
        .collect())
}

/// A complete listing of a label's open and recently closed issues, as the reporting job caches
/// it: open ones newest first, at most [`SNAPSHOT_MAX_ISSUES_PER_REPOSITORY`], and closed ones
/// that ArtiDezi did not fix (`fixed`) newest closed first, at most
/// [`SNAPSHOT_MAX_CLOSED_PER_REPOSITORY`]; each cut to the snapshot limits.
pub(crate) fn cached_listing(
    mut issues: Vec<artidezi_forge::Issue>,
    closed: Vec<artidezi_forge::Issue>,
    fixed: &BTreeSet<u64>,
    bot_login: &str,
) -> Listing {
    issues.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then(b.number.cmp(&a.number))
    });
    let omitted = issues
        .len()
        .saturating_sub(SNAPSHOT_MAX_ISSUES_PER_REPOSITORY) as u32;
    let mut closed: Vec<_> = closed
        .into_iter()
        .filter(|issue| !fixed.contains(&issue.number))
        .collect();
    closed.sort_by(|a, b| {
        b.closed_at()
            .cmp(&a.closed_at())
            .then(b.number.cmp(&a.number))
    });
    let closed_omitted = closed
        .len()
        .saturating_sub(SNAPSHOT_MAX_CLOSED_PER_REPOSITORY) as u32;
    Listing {
        issues: issues
            .into_iter()
            .take(SNAPSHOT_MAX_ISSUES_PER_REPOSITORY)
            .map(|issue| snapshot_issue(issue, bot_login))
            .collect(),
        omitted,
        closed: closed
            .into_iter()
            .take(SNAPSHOT_MAX_CLOSED_PER_REPOSITORY)
            .map(|issue| snapshot_issue(issue, bot_login))
            .collect(),
        closed_omitted,
    }
}

/// Moves issues from `queues` into the snapshot's open (or `closed`) lists while the estimated
/// size stays within `limit`. Repositories take turns, so one with many issues cannot crowd out
/// the others; each keeps its first issues and counts the rest as omitted.
fn fill_snapshot(
    snapshot: &mut IssueSnapshot,
    mut queues: Vec<VecDeque<SnapshotIssue>>,
    closed: bool,
    limit: usize,
    size: &mut usize,
) {
    loop {
        let mut added = false;
        for (repository, queue) in snapshot.repositories.iter_mut().zip(&mut queues) {
            let Some(issue) = queue.pop_front() else {
                continue;
            };
            // The separating comma; fewer omitted digits only make the estimate larger.
            let cost = serialized_len(&issue) + 1;
            if *size + cost > limit {
                queue.clear();
                continue;
            }
            *size += cost;
            if closed {
                repository.closed.push(issue);
                repository.closed_omitted -= 1;
            } else {
                repository.issues.push(issue);
                repository.omitted -= 1;
            }
            added = true;
        }
        if !added {
            break;
        }
    }
}

/// Bounds listed issues to the snapshot limits. Open issues come first and fill at most
/// [`SNAPSHOT_MAX_OPEN_BYTES`]; closed issues fill the rest of [`SNAPSHOT_MAX_TOTAL_BYTES`]. Within
/// each, repositories take turns, so one with many issues cannot crowd out the others; each keeps
/// its newest issues and counts the rest as omitted, with those its listing already left out.
pub(crate) fn bound_snapshot(listed: Vec<(RepositoryId, Listing)>) -> IssueSnapshot {
    let mut snapshot = IssueSnapshot {
        repositories: listed
            .iter()
            .map(|(id, listing)| SnapshotRepository {
                id: id.clone(),
                issues: Vec::new(),
                omitted: listing.issues.len() as u32 + listing.omitted,
                closed: Vec::new(),
                closed_omitted: listing.closed.len() as u32 + listing.closed_omitted,
            })
            .collect(),
    };
    let (open, closed): (Vec<VecDeque<_>>, Vec<VecDeque<_>>) = listed
        .into_iter()
        .map(|(_, listing)| {
            (
                listing
                    .issues
                    .into_iter()
                    .take(SNAPSHOT_MAX_ISSUES_PER_REPOSITORY)
                    .collect(),
                listing
                    .closed
                    .into_iter()
                    .take(SNAPSHOT_MAX_CLOSED_PER_REPOSITORY)
                    .collect(),
            )
        })
        .unzip();
    let mut size = serialized_len(&snapshot);
    fill_snapshot(
        &mut snapshot,
        open,
        false,
        SNAPSHOT_MAX_OPEN_BYTES,
        &mut size,
    );
    fill_snapshot(
        &mut snapshot,
        closed,
        true,
        SNAPSHOT_MAX_TOTAL_BYTES,
        &mut size,
    );
    // The estimate leaves out the keys of lists that were empty: drop closed issues first.
    while serialized_len(&snapshot) > SNAPSHOT_MAX_TOTAL_BYTES {
        if let Some(repository) = snapshot
            .repositories
            .iter_mut()
            .max_by_key(|r| r.closed.len())
            .filter(|r| !r.closed.is_empty())
        {
            repository.closed.pop();
            repository.closed_omitted += 1;
            continue;
        }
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
    /// The label's open and recently closed issues in each repository that may receive issues,
    /// from the reporting job's cached listings, without those ArtiDezi fixed, bounded. Makes no forge request: a missing, failed or too old listing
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
            let instance = ForgeInstance::frozen(repository, &self.config)
                .ok_or_else(|| format!("the forge of {id} is no longer configured"))?;
            let cached = self
                .db
                .improvement_issue_snapshot(
                    &repository.forge,
                    &repository.remote,
                    &improvements.label,
                )
                .map_err(|error| format!("the issue listing of {id} cannot be read: {error}"))?;
            let mut listing = current_listing(id, cached, &instance, now)?;
            // A fix that merged after the listing was taken: its issue closed for good.
            let fixed =
                fixed_issue_numbers(&self.db, &repository.forge, &repository.remote, &instance)
                    .map_err(|error| format!("the fixed issues of {id} cannot be read: {error}"))?;
            listing
                .closed
                .retain(|issue| !fixed.contains(&issue.number));
            listed.push((id.clone(), listing));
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
    /// Lists the label's open and recently closed issues again in each repository that may receive
    /// issues, for task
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
            let mut cached = db.improvement_issue_snapshot(&key.0, &key.1, &key.2)?;
            // A listing of another instance than the configured one, or for another bot, is
            // dropped and taken again at once: task preparation must never freeze it.
            if let Some(stale) = &cached
                && config.forges.get(&key.0).is_none_or(|forge| {
                    ForgeInstance::of_listing(stale)
                        .mismatch(&ForgeInstance::configured(forge))
                        .is_some()
                })
            {
                db.forget_improvement_issue_snapshot(&key.0, &key.1, &key.2)?;
                cached = None;
            }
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
            if self.stopped() {
                errors.push(self.stop_reason().into());
                return Ok(());
            }
            let remote = remotes
                .remove(&(forge.clone(), remote.clone(), label.clone()))
                .unwrap_or(remote);
            let Some(instance) = config.forges.get(&forge).map(ForgeInstance::configured) else {
                continue;
            };
            let started = now;
            let listed = self.listing_client(&forge).and_then(|client| {
                let open = client.list_open_issues_with_label(&remote, &label)?;
                let closed = client.list_closed_issues_with_label(
                    &remote,
                    &label,
                    started - SNAPSHOT_CLOSED_WINDOW,
                )?;
                Ok((open, closed))
            });
            let mut snapshot = ImprovementIssueSnapshot {
                forge,
                remote: remote.clone(),
                label,
                bot_login: instance.bot_login.clone(),
                provider: instance.provider.clone(),
                api_base_url: instance.api_base_url.clone(),
                issues: None,
                omitted: 0,
                closed_issues: None,
                closed_omitted: 0,
                listed_at: None,
                attempted_at: started,
                failure: None,
                refresh_due: false,
            };
            match listed {
                Ok((open, closed)) => {
                    let fixed = fixed_issue_numbers(db, &snapshot.forge, &remote, &instance)?;
                    let listing = cached_listing(open, closed, &fixed, &snapshot.bot_login);
                    snapshot.issues = Some(listing.issues);
                    snapshot.omitted = listing.omitted;
                    snapshot.closed_issues = Some(listing.closed);
                    snapshot.closed_omitted = listing.closed_omitted;
                    snapshot.listed_at = Some(started);
                }
                Err(error @ OrchestratorError::Store(_)) => return Err(error),
                // Waiting for a known backoff sent nothing: listed once it ends.
                Err(OrchestratorError::Forge(ForgeError::RetryAfter {
                    cause: RetryCause::Backoff,
                    ..
                })) => continue,
                // Cut short by the pass, which tells nothing about the forge: listed next time.
                Err(error) if self.stopped() => {
                    errors.push(format!("issue listing of {remote}: {error}"));
                    errors.push(self.stop_reason().into());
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
            closed_at: None,
        }
    }

    fn closed(number: u64, body_bytes: usize) -> SnapshotIssue {
        SnapshotIssue {
            closed_at: Some(Timestamp::now()),
            ..issue(number, body_bytes)
        }
    }

    #[test]
    fn listings_count_only_for_their_instance_and_bot() {
        let instance = ForgeInstance {
            provider: "forgejo".into(),
            api_base_url: "https://forge.example.org/api/v1".into(),
            bot_login: "artidezi".into(),
        };
        let now = Timestamp::now();
        let cached = ImprovementIssueSnapshot {
            forge: "forge".into(),
            remote: "org/app".into(),
            label: "artidezi-improvement".into(),
            bot_login: "ArtiDezi".into(),
            provider: "forgejo".into(),
            api_base_url: "https://forge.example.org/api/v1".into(),
            issues: Some(vec![issue(1, 10)]),
            omitted: 0,
            closed_issues: Some(vec![closed(2, 10)]),
            closed_omitted: 0,
            listed_at: Some(now),
            attempted_at: now,
            failure: None,
            refresh_due: false,
        };
        let id: RepositoryId = "app".into();
        let wanted = |instance: &ForgeInstance| {
            current_listing(&id, Some(cached.clone()), instance, now).map(|l| l.issues.len())
        };
        // Equivalent spellings of the URL and the login's case do not matter.
        for url in [
            "https://forge.example.org/api/v1/",
            "HTTPS://Forge.Example.ORG:443/api/v1",
        ] {
            let same = ForgeInstance {
                api_base_url: url.into(),
                ..instance.clone()
            };
            assert_eq!(wanted(&same), Ok(1), "{url}");
        }
        for (other, reason) in [
            (
                ForgeInstance {
                    api_base_url: "https://forge.example.org:8443/api/v1".into(),
                    ..instance.clone()
                },
                "another forge instance",
            ),
            (
                ForgeInstance {
                    api_base_url: "https://forge.example.org/API/v1".into(),
                    ..instance.clone()
                },
                "another forge instance",
            ),
            (
                ForgeInstance {
                    api_base_url: "https://other.example.org/api/v1".into(),
                    ..instance.clone()
                },
                "another forge instance",
            ),
            (
                ForgeInstance {
                    provider: "github".into(),
                    ..instance.clone()
                },
                "another forge instance",
            ),
            (
                ForgeInstance {
                    bot_login: "someone".into(),
                    ..instance.clone()
                },
                "another bot login",
            ),
        ] {
            let error = wanted(&other).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
        // Listings stored before the instance was recorded match none.
        let legacy = ImprovementIssueSnapshot {
            provider: String::new(),
            api_base_url: String::new(),
            ..cached.clone()
        };
        assert!(current_listing(&id, Some(legacy), &instance, now).is_err());
        // Listings taken before closed issues were listed are not complete.
        let open_only = ImprovementIssueSnapshot {
            closed_issues: None,
            ..cached.clone()
        };
        let error = current_listing(&id, Some(open_only), &instance, now)
            .err()
            .unwrap();
        assert!(error.contains("failed"), "{error}");
    }

    #[test]
    fn snapshots_keep_the_newest_issues_within_their_bounds() {
        let many: Vec<_> = (0..150).rev().map(|n| issue(n, 10)).collect();
        let snapshot = bound_snapshot(vec![(
            "app".into(),
            Listing {
                issues: many,
                omitted: 0,
                closed: vec![],
                closed_omitted: 0,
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
        let listing = |issues| Listing {
            issues,
            omitted: 0,
            closed: vec![],
            closed_omitted: 0,
        };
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
    fn closed_issues_fill_what_open_ones_leave_of_the_budget() {
        let large = |make: fn(u64, usize) -> SnapshotIssue, base: u64, count: u64| -> Vec<_> {
            (0..count)
                .map(|n| make(base + n, SNAPSHOT_MAX_BODY_BYTES))
                .collect()
        };
        // Open issues fill their share; closed ones still get the rest, in both repositories.
        let snapshot = bound_snapshot(vec![
            (
                "app".into(),
                Listing {
                    issues: large(issue, 0, 40),
                    omitted: 0,
                    closed: large(closed, 1000, 40),
                    closed_omitted: 7,
                },
            ),
            (
                "lib".into(),
                Listing {
                    issues: large(issue, 100, 40),
                    omitted: 0,
                    closed: large(closed, 2000, 40),
                    closed_omitted: 0,
                },
            ),
        ]);
        assert!(serialized_len(&snapshot) <= SNAPSHOT_MAX_TOTAL_BYTES);
        let open_only = IssueSnapshot {
            repositories: snapshot
                .repositories
                .iter()
                .map(|r| SnapshotRepository {
                    closed: vec![],
                    closed_omitted: 0,
                    ..r.clone()
                })
                .collect(),
        };
        assert!(serialized_len(&open_only) <= SNAPSHOT_MAX_OPEN_BYTES);
        for (repository, (open, first, listed_omitted)) in snapshot
            .repositories
            .iter()
            .zip([(0, 1000, 7), (100, 2000, 0)])
        {
            assert_eq!(repository.issues[0].number, open);
            assert_eq!(repository.closed[0].number, first);
            assert!(repository.closed.len() >= 4, "{}", repository.closed.len());
            assert_eq!(
                repository.closed.len() as u32 + repository.closed_omitted,
                40 + listed_omitted
            );
        }

        // Few open issues leave more room for closed ones.
        let snapshot = bound_snapshot(vec![(
            "app".into(),
            Listing {
                issues: vec![issue(1, 10)],
                omitted: 0,
                closed: large(closed, 1000, SNAPSHOT_MAX_CLOSED_PER_REPOSITORY as u64 + 5),
                closed_omitted: 0,
            },
        )]);
        let app = &snapshot.repositories[0];
        assert_eq!(app.issues.len(), 1);
        assert!(app.closed.len() > 30, "{}", app.closed.len());
        assert_eq!(
            app.closed.len() + app.closed_omitted as usize,
            SNAPSHOT_MAX_CLOSED_PER_REPOSITORY + 5
        );
        assert!(serialized_len(&snapshot) <= SNAPSHOT_MAX_TOTAL_BYTES);
    }

    #[test]
    fn cached_listings_order_closed_issues_and_leave_out_fixed_ones() {
        let forge_issue = |number: u64, closed_days_ago: Option<i64>| {
            let now = Timestamp::now();
            artidezi_forge::Issue {
                number,
                url: format!("https://forge.example.org/org/app/issues/{number}"),
                title: format!("Issue {number}"),
                body: String::new(),
                author: artidezi_forge::Actor {
                    login: "ann".into(),
                    bot: false,
                },
                labels: vec!["artidezi-improvement".into()],
                state: match closed_days_ago {
                    Some(days) => artidezi_forge::IssueState::Closed {
                        at: now - SignedDuration::from_secs(days * 86_400),
                    },
                    None => artidezi_forge::IssueState::Open,
                },
                created_at: now - SignedDuration::from_secs(number as i64),
                updated_at: now,
            }
        };
        let mut closed: Vec<_> = (0..60)
            .map(|n| forge_issue(100 + n, Some(n as i64)))
            .collect();
        closed.reverse();
        let fixed = BTreeSet::from([100, 101]);
        let listing = cached_listing(vec![forge_issue(1, None)], closed, &fixed, "artidezi");
        assert_eq!(listing.issues.len(), 1);
        assert!(listing.issues[0].closed_at.is_none());
        // Newest closed first, the fixed ones left out, at most 50 and the rest counted.
        assert_eq!(listing.closed.len(), SNAPSHOT_MAX_CLOSED_PER_REPOSITORY);
        assert_eq!(listing.closed[0].number, 102);
        assert!(listing.closed.iter().all(|issue| issue.closed_at.is_some()));
        assert_eq!(listing.closed_omitted, 8);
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
