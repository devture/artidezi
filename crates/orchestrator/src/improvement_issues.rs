// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Reporting of improvement findings as forge issues. Its own delivery: it works only from the
//! `improvement_issues` rows and the task's events, never changes a task's state, and starts only
//! once the assessment delivered its verdict. Every write is planned before and receipted after,
//! so a lost response is recovered by the finding's marker instead of writing twice.
//!
//! It runs as its own periodic job, outside the serialized controller operation, so that a slow
//! issue forge never keeps a worker result from being ingested or a verdict from being delivered.
//! [`ImprovementReporter`] reaches the database through the state handle (short, transactional
//! changes) and the forges through their improvement lanes, without the orchestrator's lock.
//! Every step that sends forge requests for these rows belongs here, and must follow the same
//! rules: one pass at a time, every request on the improvement lane and within the pass's
//! deadline, and each row reread and changed only from the state it was read in (a compare-and-set
//! in [`artidezi_store::Db::change_improvement_issue`]), so that changes made meanwhile by the
//! controller's maintenance, such as a task retiring, are respected.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use artidezi_config::ResolvedProjectPolicy;
use artidezi_config::model::{same_api_base_url, same_bot_login};
use artidezi_config::resolve::{PullRequestSource, ResolvedRepository};
use artidezi_contract::improvements::{
    CoveredFinding, Finding, ImprovementsDocument, JobImprovements, NewFinding, TEXT_MAX_BYTES,
    TITLE_MAX_CHARS, decode_improvements,
};
use artidezi_contract::job::Job;
use artidezi_contract::time::{SignedDuration, Timestamp};
use artidezi_forge::{Deadline, ForgeAdapter, ForgeError, ImprovementClient, NewIssue, RetryCause};
use artidezi_store::model::*;

use crate::improvements::{MARKER_PREFIX, standalone_marker};
use crate::instance_guard::{Guarded, delivery_instance_changed, frozen_policy, instance_changed};
use crate::source_publish::{digest, evidence_details, inline_code, limited, markdown_prose};
use crate::state::StateAccess;
use crate::{Orchestrator, OrchestratorError, Result, issue_backoff_key};

/// Rows reported per pass at most, so that one pass stays short: every row can take several
/// requests.
const ISSUES_PER_PASS: u32 = 8;
/// The default deadline of one reporting pass; see [`ImprovementReporter::deadline`].
pub(crate) const REPORTING_DEADLINE: std::time::Duration = std::time::Duration::from_secs(300);
/// Events that deliver an assessment's verdict, besides receipts for all its proposals.
const DELIVERY_EVENTS: &[&str] = &[
    "assessment.published",
    "source.merge_accepted",
    "source.merge_observed",
    DELIVERY_OBSERVED,
];
/// A delivery the forge shows although no receipt was recorded, for a task that retired since.
const DELIVERY_OBSERVED: &str = "improvement.delivery_observed";
const ISSUE_PLANNED: &str = "improvement.issue_planned";
const COMMENT_PLANNED: &str = "improvement.comment_planned";

/// The marker of one finding's issue or comment.
pub(crate) fn finding_marker(finding_id: &str) -> String {
    format!("{MARKER_PREFIX}{finding_id} -->")
}

/// Where an assessment's verdict stands for the rows of one attempt.
enum Verdict {
    Delivered,
    /// Not delivered yet; the task may still deliver it.
    Undelivered,
    /// The task retired without delivering it.
    Retired,
}

/// Why a row stops, with its state and event.
fn settle(
    state: ImprovementIssueState,
    event: &str,
    payload: serde_json::Value,
) -> ImprovementIssueChange {
    ImprovementIssueChange {
        state,
        issue: None,
        retry_count: None,
        next_attempt_at: None,
        event: event.into(),
        payload,
    }
}

/// Everything rendering needs to know about the assessment that found a finding.
pub(crate) struct Found<'a> {
    pub(crate) source: &'a PullRequestSource,
    /// The remote of the source's repository.
    source_remote: &'a str,
    /// The commit the finding's repository was assessed at.
    pub(crate) commit: String,
}

impl Found<'_> {
    /// How a page in `remote` refers to the source pull request.
    fn source_reference(&self, remote: &str) -> String {
        if self.source_remote.eq_ignore_ascii_case(remote) {
            format!("#{}", self.source.number)
        } else {
            format!("{}#{}", self.source_remote, self.source.number)
        }
    }

    fn first_line(&self) -> String {
        let commit: String = self.source.input.commit.as_str().chars().take(12).collect();
        format!(
            "Found while assessing {} at `{commit}`. The change was not held back for it.",
            self.source.url.trim()
        )
    }
}

/// The issue's title: one line, at most the finding limit, without mentions.
fn issue_title(finding: &NewFinding) -> String {
    limited(&finding.title.replace(['\n', '\r'], " "), TITLE_MAX_CHARS)
}

/// A closed issue that a finding raises again: its number and when it closed.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Reraised {
    number: u64,
    closed_at: Timestamp,
}

/// The closed snapshot issue of the row's repository that `finding` raises again, if any.
fn reraised(
    section: &JobImprovements,
    repository_id: &str,
    finding: &NewFinding,
) -> Option<Reraised> {
    let number = finding.reraises?;
    let issue = section
        .snapshot
        .as_ref()?
        .closed_issue(&repository_id.into(), number)?;
    Some(Reraised {
        number,
        closed_at: issue.closed_at?,
    })
}

/// The most recently closed snapshot issue of the row's repository with exactly the title the
/// finding's issue would have, unless the finding raises that very issue again: a person decided
/// against it. Raising the latest closure again supersedes earlier ones with the same title.
fn closed_title_issue(
    section: &JobImprovements,
    repository_id: &str,
    finding: &NewFinding,
) -> Option<u64> {
    let title = issue_title(finding);
    section
        .snapshot
        .as_ref()?
        .repositories
        .iter()
        .filter(|r| r.id.as_str() == repository_id)
        .flat_map(|r| &r.closed)
        .filter(|issue| issue.title == title)
        .max_by_key(|issue| (issue.closed_at, issue.number))
        .map(|issue| issue.number)
        .filter(|number| finding.reraises != Some(*number))
}

/// The issue body, rendered from the structured fields with the same sanitizing as reviews.
fn issue_body(
    finding: &NewFinding,
    found: &Found<'_>,
    repository: &ResolvedRepository,
    forge: &artidezi_config::model::Forge,
    report_only: bool,
    reraised: Option<Reraised>,
    finding_id: &str,
) -> String {
    let mut body = format!("{}\n\n", found.first_line());
    if let Some(reraised) = reraised {
        let closed: String = reraised.closed_at.to_rfc3339().chars().take(10).collect();
        writeln!(
            body,
            "Previously reported in #{}, closed {closed}. What is new since:\n\n{}\n",
            reraised.number,
            markdown_prose(
                finding.new_evidence.as_deref().unwrap_or_default(),
                TEXT_MAX_BYTES
            )
        )
        .unwrap();
    }
    for (heading, text) in [("What", &finding.what), ("Why it matters", &finding.why)] {
        writeln!(
            body,
            "### {heading}\n\n{}\n",
            markdown_prose(text, TEXT_MAX_BYTES)
        )
        .unwrap();
    }
    let commit: String = found.commit.chars().take(12).collect();
    writeln!(body, "### Where\n\nAs of `{commit}`:\n").unwrap();
    for anchor in &finding.locations {
        let label = match anchor.line {
            Some(line) => format!("{}:{line}", anchor.path),
            None => anchor.path.clone(),
        };
        writeln!(
            body,
            "- [{}]({}): {}",
            inline_code(&label, 300),
            forge.file_web_url(&repository.remote, &found.commit, &anchor.path, anchor.line),
            inline_code(&anchor.anchor, 300)
        )
        .unwrap();
    }
    writeln!(
        body,
        "\n### Suggested fix\n\n{}\n",
        markdown_prose(&finding.suggested_fix, TEXT_MAX_BYTES)
    )
    .unwrap();
    let evidence = evidence_details(&finding.evidence, repository);
    if !evidence.is_empty() {
        writeln!(body, "{evidence}").unwrap();
    }
    if report_only {
        body.push_str("ArtiDezi does not change this repository.");
    } else {
        write!(
            body,
            "ArtiDezi will open a PR that fixes this issue once {} lands. Close the issue to skip it.",
            found.source_reference(&repository.remote)
        )
        .unwrap();
    }
    write!(body, "\n\n{}", finding_marker(finding_id)).unwrap();
    body
}

/// The comment that adds a `covered` entry's new evidence to ArtiDezi's issue.
fn covered_comment(evidence: &str, found: &Found<'_>, finding_id: &str) -> String {
    format!(
        "{}\n\n{}\n\n{}",
        found
            .first_line()
            .replace("Found while assessing", "Seen again while assessing"),
        markdown_prose(evidence, TEXT_MAX_BYTES),
        finding_marker(finding_id)
    )
}

fn invalid(message: impl Into<String>) -> OrchestratorError {
    OrchestratorError::Invalid(message.into())
}

/// A row's finding, from its accepted findings document.
pub(crate) fn stored_finding(
    db: &artidezi_store::Db,
    artifacts: &artidezi_store::ArtifactStore,
    row: &ImprovementIssue,
) -> Result<Finding> {
    let artifact = db
        .improvement_findings(&row.attempt_id)?
        .and_then(|findings| findings.document)
        .ok_or_else(|| invalid("the findings document is gone"))?;
    let document: ImprovementsDocument =
        decode_improvements(&artifacts.get(&artifact)?).map_err(|problem| invalid(problem.0))?;
    document
        .improvements
        .into_iter()
        .nth(row.entry_index as usize)
        .ok_or_else(|| invalid("the finding is missing from its document"))
}

/// The issue a row's finding would open, or the comment it would post on the issue it covers,
/// as the reporter renders it: the title (empty for a comment) and the Markdown body. For the
/// task page of dry-run assessments, which open nothing. Reads only stored state.
pub fn improvement_issue_preview(
    state: &StateAccess,
    row: &ImprovementIssue,
) -> Result<(String, String)> {
    let task = state.db.get_task(&row.task_id)?;
    let attempt = state.db.get_attempt(&row.attempt_id)?;
    let job = state.load_job(&attempt)?;
    let finding = stored_finding(&state.db, &state.artifacts, row)?;
    let policy: ResolvedProjectPolicy =
        serde_json::from_str(&task.policy_snapshot).map_err(|e| invalid(e.to_string()))?;
    let found = Pass::found(&policy, &job, &row.repository_id)?;
    match &finding {
        Finding::New(new) => {
            let reraised = job
                .improvements
                .as_ref()
                .and_then(|section| reraised(section, &row.repository_id, new));
            let repository = policy
                .repositories
                .get(&row.repository_id)
                .ok_or_else(|| invalid("the repository is not in the task's policy"))?;
            let forge = state
                .config
                .forges
                .get(&repository.forge)
                .ok_or_else(|| invalid("the repository's forge is no longer configured"))?;
            Ok((
                issue_title(new),
                issue_body(
                    new,
                    &found,
                    repository,
                    forge,
                    row.kind == ImprovementIssueKind::ReportOnly,
                    reraised,
                    &row.finding_id,
                ),
            ))
        }
        Finding::Covered(covered) => Ok((
            String::new(),
            covered
                .new_evidence
                .as_deref()
                .filter(|evidence| !evidence.trim().is_empty())
                .map(|evidence| covered_comment(evidence, &found, &row.finding_id))
                .unwrap_or_default(),
        )),
    }
}

/// Reports improvement findings outside the serialized controller operation; see the module
/// documentation. Clones share one pass at a time.
#[derive(Clone)]
pub struct ImprovementReporter {
    pub(crate) state: StateAccess,
    forges: BTreeMap<String, Arc<dyn ForgeAdapter>>,
    /// Held for a whole pass, so passes never overlap, whoever starts them.
    running: Arc<Mutex<()>>,
    /// When each project's rows were last checked against the forge; see
    /// [`crate::improvement_fixes`].
    pub(crate) checked: Arc<Mutex<BTreeMap<String, Timestamp>>>,
    /// How long one pass may take: no request starts after it and every request ends by it.
    pub deadline: std::time::Duration,
}

impl Orchestrator {
    /// The reporter of improvement issues, with the current configuration and the same forge
    /// adapters. Every reporter of this orchestrator shares its one-pass-at-a-time guard.
    pub fn improvement_reporter(&self) -> ImprovementReporter {
        ImprovementReporter {
            state: self.state_access(),
            forges: self.forges.clone(),
            running: self.improvement_reporting.clone(),
            checked: self.improvement_checks.clone(),
            deadline: self.improvement_reporting_deadline,
        }
    }

    /// One reporting pass with the current configuration; see [`ImprovementReporter::report_at`].
    /// Returns no problems when another pass is running.
    pub fn report_improvement_issues_at(&self, now: Timestamp) -> Result<Vec<String>> {
        Ok(self
            .improvement_reporter()
            .report_at(now)?
            .unwrap_or_default())
    }
}

impl ImprovementReporter {
    /// One pass over pending rows whose time has come, unless another pass is running (`None`).
    /// Returns problems that leave a row for a later pass. Pausing automatic work pauses it too.
    pub fn report_at(&self, now: Timestamp) -> Result<Option<Vec<String>>> {
        let Ok(_running) = self.running.try_lock() else {
            return Ok(None);
        };
        if self.state.db.discovery_paused()? {
            return Ok(Some(Vec::new()));
        }
        let pass = Pass::new(self);
        let result = pass.run(now);
        // Every request used the improvement lanes, which never set the forges' own backoffs.
        for (name, adapter) in &self.forges {
            if let Some(retry_at) = adapter.issue_retry_after() {
                self.state
                    .db
                    .defer_forge(&issue_backoff_key(name), retry_at)?;
            }
        }
        result.map(Some)
    }
}

impl ImprovementReporter {
    /// Only the refresh of task preparation's cached issue listings, as a pass does it last; see
    /// [`Pass::refresh_issue_snapshots`]. `None` when another pass is running.
    pub fn refresh_issue_snapshots_at(&self, now: Timestamp) -> Result<Option<Vec<String>>> {
        let Ok(_running) = self.running.try_lock() else {
            return Ok(None);
        };
        if self.state.db.discovery_paused()? {
            return Ok(Some(Vec::new()));
        }
        let pass = Pass::new(self);
        let mut errors = Vec::new();
        pass.refresh_issue_snapshots(now, &mut errors)?;
        Ok(Some(errors))
    }
}

impl ImprovementReporter {
    /// Only the confirmations of fix tasks' issues, as a pass does them; see
    /// [`Pass::confirm_fix_issues`]. `None` when another pass is running.
    pub fn confirm_fix_issues_at(&self, now: Timestamp) -> Result<Option<Vec<String>>> {
        let Ok(_running) = self.running.try_lock() else {
            return Ok(None);
        };
        if self.state.db.discovery_paused()? {
            return Ok(Some(Vec::new()));
        }
        let pass = Pass::new(self);
        let mut errors = Vec::new();
        pass.confirm_fix_issues(now, &mut errors)?;
        Ok(Some(errors))
    }
}

/// One reporting pass, with its deadline.
pub(crate) struct Pass<'a> {
    reporter: &'a ImprovementReporter,
    /// Also refuses each forge request once automatic work was paused; see [`Self::new`].
    pub(crate) deadline: Deadline,
    /// Whether the pass saw automatic work paused, which stops it like its deadline. Its forge
    /// requests set it too.
    paused: Arc<AtomicBool>,
}

impl<'a> Pass<'a> {
    fn new(reporter: &'a ImprovementReporter) -> Self {
        let paused = Arc::new(AtomicBool::new(false));
        // Asked by the improvement lanes immediately before each request, also the reads and
        // token renewals inside one adapter call: pausing during them refuses the write that
        // would follow. A pause the database cannot confirm refuses too.
        let stop = {
            let (db, paused) = (reporter.state.db.clone(), paused.clone());
            move || {
                if !paused.load(Ordering::SeqCst) && db.discovery_paused().unwrap_or(true) {
                    paused.store(true, Ordering::SeqCst);
                }
                paused.load(Ordering::SeqCst)
            }
        };
        Pass {
            reporter,
            deadline: Deadline::at(std::time::Instant::now() + reporter.deadline).with_stop(stop),
            paused,
        }
    }

    /// Whether automatic work was seen paused during this pass.
    pub(crate) fn seen_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }
}

impl std::ops::Deref for Pass<'_> {
    type Target = ImprovementReporter;

    fn deref(&self) -> &ImprovementReporter {
        self.reporter
    }
}

/// A forge of the instance a row or an assessment froze, granted only by the instance guard
/// ([`Pass::frozen_forge`], [`Pass::row_forge`]): the reporter's only way to a forge for a row or
/// an assessment.
pub(crate) struct FrozenForge<'p> {
    pass: &'p Pass<'p>,
    name: String,
}

impl<'p> FrozenForge<'p> {
    /// The improvement client for one request; see [`Pass::client`].
    pub(crate) fn client(&self) -> Result<Box<dyn ImprovementClient + 'p>> {
        self.pass.client(&self.name)
    }
}

/// Why a pass stopped early.
pub(crate) const OUT_OF_TIME: &str =
    "the reporting pass reached its deadline; the rest waits for the next";
/// Why a pass stopped when automatic work was paused while it ran.
pub(crate) const PAUSED: &str =
    "automatic work was paused; the reporting pass stopped and the rest waits until it resumes";

impl Pass<'_> {
    /// Whether the pass must stop: its deadline passed or automatic work was paused. A row cut
    /// short by either stays as it was, without counting as a retry, and continues in a later
    /// pass.
    pub(crate) fn stopped(&self) -> bool {
        if self.deadline.passed() || self.seen_paused() {
            return true;
        }
        // A storage failure here surfaces on the next request, which checks the pause again.
        if self.state.db.discovery_paused().unwrap_or(false) {
            self.paused.store(true, Ordering::SeqCst);
        }
        self.seen_paused()
    }

    /// Fails when the pass must stop, before a write's plan is recorded: a pause never leaves a
    /// plan behind whose write did not start.
    pub(crate) fn before_write(&self) -> Result<()> {
        if self.stopped() {
            return Err(invalid(self.stop_reason()));
        }
        Ok(())
    }

    /// Why [`Self::stopped`] stopped the pass.
    pub(crate) fn stop_reason(&self) -> &'static str {
        if self.seen_paused() {
            PAUSED
        } else {
            OUT_OF_TIME
        }
    }

    fn run(&self, now: Timestamp) -> Result<Vec<String>> {
        let db = &self.state.db;
        let mut errors = Vec::new();
        let mut remaining = ISSUES_PER_PASS;
        // Attempts by their oldest due row. Those whose verdict is not delivered yet are skipped
        // without taking a place, so they never hold up later attempts' rows.
        'attempts: for attempt_id in db.reportable_improvement_attempts(now)? {
            if remaining == 0 {
                break;
            }
            if self.stopped() {
                errors.push(self.stop_reason().into());
                break;
            }
            let attempt = db.get_attempt(&attempt_id)?;
            let task = db.get_task(&attempt.task_id)?;
            let mut verdict = self.assessment_verdict(&task, &attempt_id)?;
            if matches!(verdict, Verdict::Undelivered) {
                continue;
            }
            if matches!(verdict, Verdict::Retired) {
                // Its reads would find nothing of the delivery on another instance: the rows wait
                // until the forges point at the instances the assessment froze again.
                if let Some(reason) =
                    delivery_instance_changed(&self.state.config, &frozen_policy(&task)?)
                {
                    for row in db.reportable_improvement_issues_of(&attempt_id, now, u32::MAX)? {
                        self.leave_for_instance(&row, &reason, true, now)?;
                    }
                    continue;
                }
                // A delivery may have reached the forge just before a crash lost its receipt.
                // Its read-only checks take a row's place.
                remaining -= 1;
                match self.observe_unreceipted_delivery(&task, &attempt_id) {
                    Ok(Some(observed)) => {
                        db.record_event(
                            Some(&task.id),
                            Some(&attempt_id),
                            "orchestrator",
                            DELIVERY_OBSERVED,
                            observed,
                        )?;
                        verdict = Verdict::Delivered;
                    }
                    Ok(None) => {}
                    Err(error @ OrchestratorError::Store(_)) => return Err(error),
                    // Cut short by the pass's deadline, which is no answer: checked again next time.
                    Err(_) if self.stopped() => {
                        errors.push(self.stop_reason().into());
                        break;
                    }
                    // The rows wait for another read on the delivery-retry schedule, then are
                    // superseded: a check that keeps failing must not repeat on every pass.
                    Err(error) => {
                        errors.push(format!("improvement delivery of {attempt_id}: {error}"));
                        for row in
                            db.reportable_improvement_issues_of(&attempt_id, now, u32::MAX)?
                        {
                            // A row of another instance waits for it, also here.
                            if let Guarded::Other(reason) = self.row_forge(&row)? {
                                self.leave_for_instance(&row, &reason, true, now)?;
                                continue;
                            }
                            let change = self.delivery_check_failed(&task, &row, &error, now);
                            db.change_improvement_issue(
                                &row.finding_id,
                                ImprovementIssueState::Pending,
                                &change,
                                now,
                            )?;
                        }
                        continue;
                    }
                }
            }
            // Superseding rows writes nothing, so it takes none of the pass's rows.
            let limit = match verdict {
                Verdict::Retired => u32::MAX,
                _ => remaining,
            };
            for row in db.reportable_improvement_issues_of(&attempt_id, now, limit)? {
                // The rest waits for the next pass, oldest first.
                if self.stopped() {
                    errors.push(self.stop_reason().into());
                    break 'attempts;
                }
                // Maintenance may have changed the row since it was listed.
                let Some(row) = db
                    .get_improvement_issue(&row.finding_id)?
                    .filter(|row| row.state == ImprovementIssueState::Pending)
                    .filter(|row| row.next_attempt_at.is_none_or(|at| at <= now))
                else {
                    continue;
                };
                if matches!(verdict, Verdict::Delivered) {
                    remaining -= 1;
                }
                match self.report_improvement_issue(&task, &verdict, &row, now) {
                    Ok(()) => {}
                    Err(error) if self.stopped() => {
                        errors.push(format!("improvement {}: {error}", row.finding_id));
                        errors.push(self.stop_reason().into());
                        break 'attempts;
                    }
                    Err(error) => errors.push(format!("improvement {}: {error}", row.finding_id)),
                }
            }
        }
        // Before the other fix steps: accepted fix results may be waiting for these.
        if !self.stopped() {
            self.confirm_fix_issues(now, &mut errors)?;
        }
        if !self.stopped() {
            self.check_fixes(now, &mut errors)?;
        }
        // After the gate checks, so that a batch that just settled is read in the same pass.
        if !self.stopped() {
            self.gather_fix_contexts(now, &mut errors)?;
        }
        // Last, so that a listing includes the issues this pass opened or closed.
        if !self.stopped() {
            self.refresh_issue_snapshots(now, &mut errors)?;
        }
        Ok(errors)
    }

    /// What the forge shows of a delivery that the attempt planned without a receipt; see
    /// [`crate::source_publish::observe_unreceipted_delivery`].
    fn observe_unreceipted_delivery(
        &self,
        task: &Task,
        attempt_id: &str,
    ) -> Result<Option<serde_json::Value>> {
        let policy = frozen_policy(task)?;
        crate::source_publish::observe_unreceipted_delivery(
            &self.state.config,
            &self.state.db,
            |repository_id| {
                self.frozen_forge(&policy, repository_id)?
                    .required()?
                    .client()
            },
            task,
            attempt_id,
        )
    }

    /// The improvement client of a forge, for one request of this pass: get one before every
    /// request, since it refuses once automatic work was paused. It waits for the forge's own
    /// backoff and for the improvement lane's, which only its requests set (see
    /// [`issue_backoff_key`]).
    ///
    /// Private, so that the reporter's steps for a row or an assessment reach a forge only through
    /// the instance guard ([`Self::frozen_forge`], [`Self::row_forge`]). Only the listings of task
    /// preparation, which record the instance they were taken from, use it directly
    /// ([`Self::listing_client`]).
    fn client(&self, name: &str) -> Result<Box<dyn ImprovementClient + '_>> {
        // Pausing automatic work takes effect before the pass's next request, also in the middle
        // of a row or of one adapter call: a write never follows a pause, even after a slow read.
        // The client's deadline checks it again before each request it sends.
        if self.seen_paused() || self.state.db.discovery_paused()? {
            self.paused.store(true, Ordering::SeqCst);
            return Err(invalid(PAUSED));
        }
        for key in [name.to_owned(), issue_backoff_key(name)] {
            if let Some(retry_at) = self.state.db.forge_retry_after(&key)?
                && retry_at > Timestamp::now()
            {
                return Err(ForgeError::RetryAfter {
                    retry_at,
                    cause: RetryCause::Backoff,
                }
                .into());
            }
        }
        let adapter = self
            .forges
            .get(name)
            .ok_or_else(|| invalid(format!("unknown forge {name}")))?;
        Ok(artidezi_forge::improvement_client(
            adapter.as_ref(),
            self.deadline.clone(),
        ))
    }

    /// The client for the task preparation's listing of a repository's labelled issues, which
    /// records the instance it was taken from and is used only on that one; it is no row's.
    pub(crate) fn listing_client(&self, name: &str) -> Result<Box<dyn ImprovementClient + '_>> {
        self.client(name)
    }

    /// The forge of a repository of a frozen policy, only while it is the instance the policy
    /// froze; see [`crate::instance_guard`].
    pub(crate) fn frozen_forge(
        &self,
        frozen: &ResolvedProjectPolicy,
        repository_id: &str,
    ) -> Result<Guarded<FrozenForge<'_>>> {
        let name = frozen
            .repositories
            .get(repository_id)
            .ok_or_else(|| invalid(format!("{repository_id} is not in the task's policy")))?
            .forge
            .clone();
        Ok(
            match instance_changed(&self.state.config, frozen, repository_id, &name) {
                Some(reason) => Guarded::Other(reason),
                None => Guarded::Same(FrozenForge { pass: self, name }),
            },
        )
    }

    /// The forge of a row's issue, only while it is the instance the row's assessment froze:
    /// every step for a row starts with it, and leaves the row as it is without it.
    pub(crate) fn row_forge(&self, row: &ImprovementIssue) -> Result<Guarded<FrozenForge<'_>>> {
        let assessed = frozen_policy(&self.state.db.get_task(&row.task_id)?)?;
        Ok(
            match instance_changed(
                &self.state.config,
                &assessed,
                &row.repository_id,
                &row.forge,
            ) {
                Some(reason) => Guarded::Other(reason),
                None => Guarded::Same(FrozenForge {
                    pass: self,
                    name: row.forge.clone(),
                }),
            },
        )
    }

    fn report_improvement_issue(
        &self,
        task: &Task,
        verdict: &Verdict,
        row: &ImprovementIssue,
        now: Timestamp,
    ) -> Result<()> {
        if matches!(verdict, Verdict::Undelivered) {
            return Ok(());
        }
        // On another instance the issue would be opened or commented on where the assessment's
        // findings do not apply, and the row is not this instance's to settle either: it waits for
        // its instance, whatever the verdict.
        let forge = match self.row_forge(row)? {
            Guarded::Same(forge) => forge,
            Guarded::Other(reason) => return self.leave_for_instance(row, &reason, true, now),
        };
        let change = match verdict {
            Verdict::Undelivered => return Ok(()),
            Verdict::Retired => settle(
                ImprovementIssueState::Superseded,
                "improvement.superseded",
                serde_json::json!({"task_state": task.state.as_str()}),
            ),
            Verdict::Delivered => match self.deliver_improvement(&forge, task, row) {
                Ok(change) => change,
                // ArtiDezi's own storage failed, not the write: try again on the next pass.
                Err(error @ OrchestratorError::Store(_)) => return Err(error),
                // The pass's deadline cut it short, which tells nothing about the forge: the row
                // stays as it was, and a write that went through is found by its marker.
                Err(error) if self.stopped() => return Err(error),
                Err(error) => self.improvement_write_failed(task, row, &error, now),
            },
        };
        self.state.db.change_improvement_issue(
            &row.finding_id,
            ImprovementIssueState::Pending,
            &change,
            now,
        )?;
        // Task preparation's cached listing of the repository no longer holds every open issue.
        if change.state == ImprovementIssueState::Open {
            self.state
                .db
                .request_improvement_issue_snapshot_refresh(&row.forge, &row.remote)?;
        }
        Ok(())
    }

    /// Whether the attempt's verdict reached the forge: a published review, an accepted or
    /// observed merge, or a receipt for every adaptation proposal it planned.
    fn assessment_verdict(&self, task: &Task, attempt_id: &str) -> Result<Verdict> {
        let events = self.state.db.list_events(&task.id)?;
        let own = || {
            events
                .iter()
                .filter(|event| event.attempt_id.as_deref() == Some(attempt_id))
        };
        let repositories = |kind: &str| -> BTreeSet<String> {
            own()
                .filter(|event| event.kind == kind)
                .filter_map(|event| event.payload["repository"].as_str().map(str::to_owned))
                .collect()
        };
        let planned = repositories("publication.planned");
        if own().any(|event| DELIVERY_EVENTS.contains(&event.kind.as_str()))
            || (!planned.is_empty() && planned.is_subset(&repositories("merge_request.published")))
        {
            Ok(Verdict::Delivered)
        } else if task.state.is_terminal() {
            Ok(Verdict::Retired)
        } else {
            Ok(Verdict::Undelivered)
        }
    }

    /// Whether current configuration still grants this row's issue writes: the project still
    /// grants them for the repository (which needs a publishing assessment), and the frozen forge,
    /// API base URL, bot login and remote are the current ones.
    pub(crate) fn improvement_write_authority(
        &self,
        row: &ImprovementIssue,
    ) -> std::result::Result<(), String> {
        let project = self
            .state
            .config
            .projects
            .get(&row.project)
            .ok_or("the project is no longer configured")?;
        if !project
            .improvement_issue_write_repositories()
            .contains(row.repository_id.as_str())
        {
            return Err(format!(
                "current configuration does not grant issue writes to {}",
                row.repository_id
            ));
        }
        let repository = &project.repositories[&row.repository_id];
        let forge = self
            .state
            .config
            .forges
            .get(&row.forge)
            .ok_or("the forge is no longer configured")?;
        if repository.forge != row.forge || !repository.remote.eq_ignore_ascii_case(&row.remote) {
            return Err("the repository's forge or remote changed".into());
        }
        if !row
            .forge_api_base_url
            .as_deref()
            .is_some_and(|url| same_api_base_url(url, &forge.api_base_url))
        {
            return Err("the forge's API base URL changed".into());
        }
        if !row
            .forge_bot_login
            .as_deref()
            .is_some_and(|login| same_bot_login(login, &forge.bot_login))
        {
            return Err("the forge's bot login changed".into());
        }
        let adapter = self
            .forges
            .get(&row.forge)
            .ok_or("the forge is no longer configured")?;
        if !adapter.issue_writes_allowed_for(&row.remote) {
            return Err(format!(
                "the forge adapter does not grant issue writes to {}",
                row.remote
            ));
        }
        Ok(())
    }

    /// The finding of a row, from its accepted findings document, with the job that found it.
    fn row_finding(
        &self,
        row: &ImprovementIssue,
        task: &Task,
    ) -> Result<(Finding, Job, JobImprovements, ResolvedProjectPolicy)> {
        let attempt = self.state.db.get_attempt(&row.attempt_id)?;
        let job = self.state.load_job(&attempt)?;
        let section = job
            .improvements
            .clone()
            .ok_or_else(|| invalid("the job did not offer improvements"))?;
        let finding = stored_finding(&self.state.db, &self.state.artifacts, row)?;
        let policy =
            serde_json::from_str(&task.policy_snapshot).map_err(|e| invalid(e.to_string()))?;
        Ok((finding, job, section, policy))
    }

    /// The assessment behind a finding. Commits come from the attempt's immutable job, not the
    /// task: a revision resolves fresh bases into its job without changing the task.
    pub(crate) fn found<'a>(
        policy: &'a ResolvedProjectPolicy,
        job: &Job,
        repository_id: &str,
    ) -> Result<Found<'a>> {
        let source = policy
            .source_pull_request
            .as_ref()
            .ok_or_else(|| invalid("the assessment has no source"))?;
        let repository = job
            .repositories
            .iter()
            .find(|r| r.id.as_str() == repository_id)
            .ok_or_else(|| invalid("the repository has no assessed commit"))?;
        // The source's repository was assessed at the change itself.
        let commit = if source.repository_id == repository_id {
            repository
                .input_refs
                .iter()
                .find(|input| input.name == source.input.name)
                .map_or(&source.input.commit, |input| &input.commit)
                .0
                .clone()
        } else {
            repository.base_commit.0.clone()
        };
        Ok(Found {
            source,
            source_remote: &policy.repositories[&source.repository_id].remote,
            commit,
        })
    }

    /// The plan this row recorded for a write, if any.
    fn improvement_plan(&self, row: &ImprovementIssue, kind: &str) -> Result<Option<Event>> {
        Ok(self
            .state
            .db
            .list_events(&row.task_id)?
            .into_iter()
            .find(|event| {
                event.kind == kind && event.payload["finding_id"] == row.finding_id.as_str()
            }))
    }

    /// Writes what a delivered row reports, on the forge of its instance, and returns its
    /// settlement.
    fn deliver_improvement(
        &self,
        forge: &FrozenForge<'_>,
        task: &Task,
        row: &ImprovementIssue,
    ) -> Result<ImprovementIssueChange> {
        let (finding, job, section, policy) = self.row_finding(row, task)?;
        // Writes nothing, so it needs no authority.
        if let Finding::Covered(covered) = &finding {
            let own = section.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot
                    .repositories
                    .iter()
                    .filter(|r| r.id.as_str() == row.repository_id)
                    .flat_map(|r| &r.issues)
                    .any(|issue| issue.number == covered.issue && issue.opened_by_artidezi)
            });
            let reason = if !own {
                Some("the issue was not opened by ArtiDezi")
            } else if covered
                .new_evidence
                .as_deref()
                .is_none_or(|evidence| evidence.trim().is_empty())
            {
                Some("no new evidence")
            } else {
                None
            };
            if let Some(reason) = reason {
                return Ok(settle(
                    ImprovementIssueState::Covered,
                    "improvement.covered",
                    serde_json::json!({"issue": covered.issue, "written": false, "reason": reason}),
                ));
            }
        }
        // Writes nothing either. The frozen snapshot decides, so a retry decides the same.
        if let Finding::New(new) = &finding
            && let Some(number) = closed_title_issue(&section, &row.repository_id, new)
        {
            return Ok(settle(
                ImprovementIssueState::ClosedTitle,
                "improvement.closed_title",
                serde_json::json!({"repository": row.repository_id, "number": number}),
            ));
        }
        if let Err(reason) = self.improvement_write_authority(row) {
            return Ok(settle(
                ImprovementIssueState::Refused,
                "improvement.write_refused",
                serde_json::json!({"repository": row.repository_id, "reason": reason}),
            ));
        }
        let found = Self::found(&policy, &job, &row.repository_id)?;
        match &finding {
            Finding::New(new) => {
                let reraised = reraised(&section, &row.repository_id, new);
                self.open_improvement_issue(forge, task, row, new, &found, &policy, reraised)
            }
            Finding::Covered(covered) => {
                self.comment_covered_issue(forge, task, row, covered, &found)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_improvement_issue(
        &self,
        forge: &FrozenForge<'_>,
        task: &Task,
        row: &ImprovementIssue,
        finding: &NewFinding,
        found: &Found<'_>,
        policy: &ResolvedProjectPolicy,
        reraised: Option<Reraised>,
    ) -> Result<ImprovementIssueChange> {
        let marker = finding_marker(&row.finding_id);
        let bot_login = row.forge_bot_login.clone().unwrap_or_default();
        let label = self.state.config.projects[&row.project]
            .improvements
            .as_ref()
            .map(|improvements| improvements.label.clone())
            .ok_or_else(|| invalid("the project no longer has improvements"))?;
        let opened = |issue: &artidezi_forge::Issue| ImprovementIssueChange {
            issue: Some((issue.number, issue.url.clone())),
            ..settle(
                ImprovementIssueState::Open,
                "improvement.issue_opened",
                serde_json::json!({"repository": row.repository_id, "number": issue.number, "url": issue.url}),
            )
        };
        let plan = self.improvement_plan(row, ISSUE_PLANNED)?;
        if let Some(plan) = &plan {
            // An earlier request may have opened the issue and lost the response.
            let title = plan.payload["title"].as_str().unwrap_or_default();
            let marked: Vec<_> = forge
                .client()?
                .find_own_issues_with_marker(&row.remote, &marker, plan.at)?
                .into_iter()
                .filter(|issue| standalone_marker(&issue.body) == Some(marker.as_str()))
                .collect();
            if let Some(issue) = marked.iter().find(|issue| {
                issue.title == title && same_bot_login(&issue.author.login, &bot_login)
            }) {
                return Ok(opened(issue));
            }
            if !marked.is_empty() {
                return Ok(settle(
                    ImprovementIssueState::Conflict,
                    "improvement.issue_conflict",
                    serde_json::json!({
                        "repository": row.repository_id,
                        "issues": marked.iter().map(|issue| issue.number).collect::<Vec<_>>(),
                        "reason": "the finding's marker is on an issue that does not match the plan",
                    }),
                ));
            }
        }
        let title = issue_title(finding);
        if let Some(duplicate) = forge
            .client()?
            .list_open_issues_with_label(&row.remote, &label)?
            .into_iter()
            .find(|issue| issue.title == title)
        {
            return Ok(settle(
                ImprovementIssueState::DuplicateTitle,
                "improvement.duplicate_title",
                serde_json::json!({"repository": row.repository_id, "number": duplicate.number, "url": duplicate.url}),
            ));
        }
        let repository = &policy.repositories[&row.repository_id];
        let configured = self
            .state
            .config
            .forges
            .get(&row.forge)
            .ok_or_else(|| invalid("the forge is no longer configured"))?;
        let body = issue_body(
            finding,
            found,
            repository,
            configured,
            row.kind == ImprovementIssueKind::ReportOnly,
            reraised,
            &row.finding_id,
        );
        self.before_write()?;
        if plan.is_none() {
            self.state.db.record_event(
                Some(&task.id),
                Some(&row.attempt_id),
                "orchestrator",
                ISSUE_PLANNED,
                serde_json::json!({
                    "finding_id": row.finding_id,
                    "repository": row.repository_id,
                    "remote": row.remote,
                    "title": title,
                    "body_sha256": digest(&body),
                }),
            )?;
        }
        let issue = forge.client()?.create_issue(
            &row.remote,
            &NewIssue {
                title: plan
                    .as_ref()
                    .and_then(|plan| plan.payload["title"].as_str())
                    .map_or(title, str::to_owned),
                body,
                label,
            },
        )?;
        Ok(opened(&issue))
    }

    fn comment_covered_issue(
        &self,
        forge: &FrozenForge<'_>,
        task: &Task,
        row: &ImprovementIssue,
        finding: &CoveredFinding,
        found: &Found<'_>,
    ) -> Result<ImprovementIssueChange> {
        let marker = finding_marker(&row.finding_id);
        let bot_login = row.forge_bot_login.clone().unwrap_or_default();
        let posted = |comment: &artidezi_forge::IssueComment| {
            settle(
                ImprovementIssueState::Covered,
                "improvement.comment_posted",
                serde_json::json!({
                    "repository": row.repository_id,
                    "issue": finding.issue,
                    "comment_id": comment.id,
                    "url": comment.url,
                    "written": true,
                }),
            )
        };
        let plan = self.improvement_plan(row, COMMENT_PLANNED)?;
        if let Some(plan) = &plan {
            let comments =
                forge
                    .client()?
                    .list_issue_comments(&row.remote, finding.issue, Some(plan.at))?;
            let marked: Vec<_> = comments
                .iter()
                .filter(|comment| standalone_marker(&comment.body) == Some(marker.as_str()))
                .collect();
            if let Some(comment) = marked
                .iter()
                .find(|comment| same_bot_login(&comment.author.login, &bot_login))
            {
                return Ok(posted(comment));
            }
            if !marked.is_empty() {
                return Ok(settle(
                    ImprovementIssueState::Conflict,
                    "improvement.comment_conflict",
                    serde_json::json!({
                        "repository": row.repository_id,
                        "issue": finding.issue,
                        "reason": "the finding's marker is on a comment by someone else",
                    }),
                ));
            }
        }
        let body = covered_comment(
            finding.new_evidence.as_deref().unwrap_or_default(),
            found,
            &row.finding_id,
        );
        self.before_write()?;
        if plan.is_none() {
            self.state.db.record_event(
                Some(&task.id),
                Some(&row.attempt_id),
                "orchestrator",
                COMMENT_PLANNED,
                serde_json::json!({
                    "finding_id": row.finding_id,
                    "repository": row.repository_id,
                    "issue": finding.issue,
                    "body_sha256": digest(&body),
                }),
            )?;
        }
        let comment = forge
            .client()?
            .comment_on_issue(&row.remote, finding.issue, &body)?;
        Ok(posted(&comment))
    }

    /// A failed write: temporary failures retry on the delivery-retry schedule, counted per row;
    /// anything else, or a used-up schedule, fails the row.
    fn improvement_write_failed(
        &self,
        task: &Task,
        row: &ImprovementIssue,
        error: &OrchestratorError,
        now: Timestamp,
    ) -> ImprovementIssueChange {
        if error.is_temporary()
            && let Some(retry) = self.improvement_retry(task, row, error.to_string(), error, now)
        {
            return retry;
        }
        let mut reason = error.to_string();
        if error.is_temporary() {
            reason = format!("{reason} (still failing after {} retries)", row.retry_count);
        }
        settle(
            ImprovementIssueState::Failed,
            "improvement.issue_failed",
            serde_json::json!({"repository": row.repository_id, "entry": row.entry, "reason": reason}),
        )
    }

    /// A failed read-only check of a retired task's unreceipted delivery. Any failure, such as a
    /// deleted repository or lost access, retries on the delivery-retry schedule, counted per row
    /// with its write retries; once the schedule is used, the row is superseded as for a task that
    /// retired without delivering, with the reason that the delivery could not be confirmed.
    fn delivery_check_failed(
        &self,
        task: &Task,
        row: &ImprovementIssue,
        error: &OrchestratorError,
        now: Timestamp,
    ) -> ImprovementIssueChange {
        let reason = format!("the delivery could not be confirmed: {error}");
        if let Some(retry) = self.improvement_retry(task, row, reason.clone(), error, now) {
            return retry;
        }
        settle(
            ImprovementIssueState::Superseded,
            "improvement.superseded",
            serde_json::json!({
                "task_state": task.state.as_str(),
                "delivery": "unconfirmed",
                "reason": format!("{reason} (still failing after {} retries)", row.retry_count),
            }),
        )
    }

    /// The row's next try on the delivery-retry schedule after `error`, or `None` once the
    /// schedule is used. Waiting for a known forge backoff sent nothing, so it is not a failed try.
    pub(crate) fn improvement_retry(
        &self,
        task: &Task,
        row: &ImprovementIssue,
        reason: String,
        error: &OrchestratorError,
        now: Timestamp,
    ) -> Option<ImprovementIssueChange> {
        let limits = crate::holds::delivery_retries(&self.state.config, task);
        let wait = match error {
            OrchestratorError::Forge(ForgeError::RetryAfter { retry_at, cause }) => {
                Some((*retry_at, *cause == RetryCause::Backoff))
            }
            _ => None,
        };
        let counted = u32::from(!wait.is_some_and(|(_, backoff)| backoff));
        if limits.max == 0 || row.retry_count + counted > limits.max {
            return None;
        }
        let delay = SignedDuration::from_secs(i64::from(limits.delay_seconds(row.retry_count)));
        let at = wait.map_or(now + delay, |(retry_at, _)| retry_at.max(now + delay));
        let retry = row.retry_count + counted;
        Some(ImprovementIssueChange {
            state: ImprovementIssueState::Pending,
            issue: None,
            retry_count: Some(retry),
            next_attempt_at: Some(at),
            event: "improvement.retry_scheduled".into(),
            payload: serde_json::json!({
                "repository": row.repository_id,
                "reason": reason,
                "retry": retry,
                "max_retries": limits.max,
                "at": at,
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artidezi_contract::common::RepositoryId;
    use artidezi_contract::improvements::Anchor;
    use artidezi_contract::result::{Evidence, EvidenceKind};

    fn finding() -> NewFinding {
        NewFinding {
            repository: RepositoryId::from("app"),
            title: "Drop the ignored @legacy option".into(),
            what: "The option has no effect. <script>alert(1)</script>".into(),
            why: "It misleads readers; see [notes](javascript:alert(1)).".into(),
            locations: vec![
                Anchor {
                    path: "config/settings.php".into(),
                    anchor: "$legacyOption".into(),
                    line: Some(57),
                },
                Anchor {
                    path: "README.md".into(),
                    anchor: "Configuration".into(),
                    line: None,
                },
            ],
            suggested_fix: "Remove it.".into(),
            evidence: vec![Evidence {
                kind: EvidenceKind::Changelog,
                source: "https://example.org/changelog".into(),
                note: "Deprecated in 2.0.".into(),
            }],
            reraises: None,
            new_evidence: None,
        }
    }

    #[test]
    fn issue_bodies_are_rendered_and_sanitized_by_the_controller() {
        let config =
            artidezi_config::parse(include_str!("../../config/tests/fixtures/valid.yaml")).unwrap();
        let mut forge = config.forges.values().next().unwrap().clone();
        forge.provider = artidezi_config::model::ForgeProvider::Github;
        forge.web_base_url = None;
        let source: PullRequestSource = serde_json::from_value(serde_json::json!({
            "tracking_id": "src", "repository_id": "app", "number": 12,
            "url": "https://github.com/org/app/pull/12", "author": "renovate[bot]",
            "source_branch": "renovate/x", "target_branch": "main", "handler_id": "h",
            "input": {"name": "source-pr", "commit": "0123456789abcdef0123456789abcdef01234567",
                      "bundle": {"sha256": "0".repeat(64), "size": 0}}
        }))
        .unwrap();
        let repository: ResolvedRepository = serde_json::from_value(serde_json::json!({
            "forge": "github", "forge_provider": "github", "remote": "org/app", "branch": "main",
            "description": "", "access": "read_write", "setup_recipe": [], "verification_recipe": [],
            "allowed_paths": null, "tagging": null
        }))
        .unwrap();
        let found = Found {
            source: &source,
            source_remote: "org/app",
            commit: source.input.commit.0.clone(),
        };
        let title = issue_title(&finding());
        assert_eq!(title, "Drop the ignored @\u{200b}legacy option");
        let body = issue_body(
            &finding(),
            &found,
            &repository,
            &forge,
            false,
            None,
            "att_1:0",
        );
        assert!(!crate::source_publish::tests::assert_http_only(&body).is_empty());
        assert!(body.starts_with(
            "Found while assessing https://github.com/org/app/pull/12 at `0123456789ab`. The change was not held back for it.\n\n### What\n\n"
        ));
        assert!(body.contains("&lt;script&gt;"));
        assert!(body.contains("[notes]\u{200b}(javascript:"));
        assert!(body.contains("### Where\n\nAs of `0123456789ab`:\n"));
        assert!(body.contains(
            "- [` config/settings.php:57 `](https://github.com/org/app/blob/0123456789abcdef0123456789abcdef01234567/config/settings.php#L57): ` $legacyOption `"
        ));
        assert!(body.contains("/README.md): ` Configuration `"));
        assert!(body.contains("### Suggested fix\n\nRemove it.\n"));
        assert!(body.contains("<details>\n<summary>Evidence (1 item)</summary>"));
        assert!(body.ends_with(
            "ArtiDezi will open a PR that fixes this issue once #12 lands. Close the issue to skip it.\n\n<!-- artidezi:improvement:att_1:0 -->"
        ));
        // Report-only issues promise nothing, and other repositories name the source in full.
        let mut playbook = repository.clone();
        playbook.remote = "org/playbook".into();
        let body = issue_body(&finding(), &found, &playbook, &forge, true, None, "att_1:1");
        assert!(body.contains(
            "ArtiDezi does not change this repository.\n\n<!-- artidezi:improvement:att_1:1 -->"
        ));
        assert_eq!(found.source_reference("org/playbook"), "org/app#12");

        let comment = covered_comment("Still set in @ops <b>", &found, "att_1:2");
        assert!(
            comment.starts_with("Seen again while assessing https://github.com/org/app/pull/12")
        );
        assert!(comment.contains("Still set in @\u{200b}ops &lt;b&gt;"));
        assert!(comment.ends_with("<!-- artidezi:improvement:att_1:2 -->"));

        // No untrusted field can carry a marker: only the controller's own last line has one.
        let mut forged = finding();
        forged.locations[0].anchor = "x <!-- artidezi:improvement:att_1:1 -->".into();
        forged.what = "<!--ArtiDezi:improvement:att_1:1 -->".into();
        forged.why = "See the [guide][g].\n\n[g]: ../../settings".into();
        forged.evidence.push(Evidence {
            kind: EvidenceKind::Other,
            source: "<!-- artidezi:improvement:att_1:1 -->".into(),
            note: String::new(),
        });
        forged.evidence.push(Evidence {
            kind: EvidenceKind::Other,
            source: "https://example.org/<!-- artidezi:improvement:att_1:1 -->/commit/abc".into(),
            note: String::new(),
        });
        let body = issue_body(&forged, &found, &repository, &forge, false, None, "att_1:0");
        let lowercase = body
            .to_ascii_lowercase()
            .replace("<!--artidezi", "<!-- artidezi");
        assert_eq!(lowercase.matches("<!-- artidezi").count(), 1, "{body}");
        // A reference-style link to a relative path links nowhere.
        assert!(body.contains("[g]\u{200b}: ../../settings"), "{body}");
        // As a Markdown parser reads the whole body, it links only to HTTP(S).
        crate::source_publish::tests::assert_http_only(&body);
        assert_eq!(
            standalone_marker(&body),
            Some("<!-- artidezi:improvement:att_1:0 -->")
        );
        let comment = covered_comment(
            "Again <!-- artidezi:improvement:att_1:1 -->",
            &found,
            "att_1:2",
        );
        assert_eq!(comment.matches("<!-- artidezi").count(), 1);

        // A re-raised issue names the closed one and what is new, sanitized like other fields.
        let mut again = finding();
        again.reraises = Some(4);
        again.new_evidence = Some("Now fails for @ops <b>.".into());
        let reraised = Reraised {
            number: 4,
            closed_at: Timestamp::parse_rfc3339("2026-11-02T10:00:00Z").unwrap(),
        };
        let body = issue_body(
            &again,
            &found,
            &repository,
            &forge,
            false,
            Some(reraised),
            "att_1:3",
        );
        assert!(body.contains(
            "The change was not held back for it.\n\nPreviously reported in #4, closed 2026-11-02. What is new since:\n\nNow fails for @\u{200b}ops &lt;b&gt;.\n\n### What\n\n"
        ), "{body}");
    }

    #[test]
    fn closed_issues_block_their_title_unless_raised_again() {
        use artidezi_contract::improvements::{
            ImprovementLevel, IssueSnapshot, SnapshotIssue, SnapshotRepository,
        };
        let closed = |number: u64, title: &str| SnapshotIssue {
            number,
            title: title.into(),
            author: "ann".into(),
            opened_by_artidezi: false,
            body: String::new(),
            body_truncated: false,
            closed_at: Some(Timestamp::parse_rfc3339("2026-11-02T10:00:00Z").unwrap()),
        };
        let title = issue_title(&finding());
        let section = JobImprovements {
            level: ImprovementLevel::Important,
            instructions: String::new(),
            max_issues: 5,
            repositories: vec!["app".into(), "lib".into()],
            snapshot: Some(IssueSnapshot {
                repositories: vec![
                    SnapshotRepository {
                        id: "app".into(),
                        issues: vec![],
                        omitted: 0,
                        closed: vec![closed(4, &title), closed(5, "Other debt")],
                        closed_omitted: 0,
                    },
                    SnapshotRepository {
                        id: "lib".into(),
                        issues: vec![],
                        omitted: 0,
                        closed: vec![closed(6, &title)],
                        closed_omitted: 0,
                    },
                ],
            }),
        };
        let mut new = finding();
        assert_eq!(closed_title_issue(&section, "app", &new), Some(4));
        assert_eq!(closed_title_issue(&section, "lib", &new), Some(6));
        // Raising another closed issue again does not lift the guard of this one.
        new.reraises = Some(5);
        assert_eq!(closed_title_issue(&section, "app", &new), Some(4));
        assert_eq!(reraised(&section, "app", &new).map(|r| r.number), Some(5));
        new.reraises = Some(4);
        assert_eq!(closed_title_issue(&section, "app", &new), None);
        assert_eq!(reraised(&section, "app", &new).map(|r| r.number), Some(4));
        // Only a closed issue of the finding's own repository can be raised again.
        assert!(reraised(&section, "lib", &new).is_none());
        new.title = "Something else".into();
        new.reraises = None;
        assert_eq!(closed_title_issue(&section, "app", &new), None);

        // A re-raised issue that was closed again: only raising the latest closure lifts the guard.
        let mut section = section;
        let repository = &mut section.snapshot.as_mut().unwrap().repositories[0];
        let mut later = closed(80, &title);
        later.closed_at = Some(Timestamp::parse_rfc3339("2026-11-20T10:00:00Z").unwrap());
        repository.closed.insert(0, later);
        let mut new = finding();
        assert_eq!(closed_title_issue(&section, "app", &new), Some(80));
        new.reraises = Some(4);
        assert_eq!(closed_title_issue(&section, "app", &new), Some(80));
        new.reraises = Some(80);
        assert_eq!(closed_title_issue(&section, "app", &new), None);
    }
}
