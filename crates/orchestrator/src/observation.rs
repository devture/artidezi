// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Observation-only forge reads for attention: activity from people and Renovate health in the
//! repositories that projects discover pull requests in.
//!
//! Nothing observed here starts or changes work. Each watched repository is read on its own
//! staggered schedule: an incremental listing of issues and pull requests from a watermark, an
//! incremental listing of conversation comments, reviews of pull requests that changed, and a
//! bounded backfill of the history of threads that were open at enrollment. A periodic complete
//! listing catches what incremental listings miss. Discovery shares its open pull request listing,
//! which carries target branches. Observation runs while automatic work is paused; the attention
//! projection turns the stored inventory into items without any forge request.

use std::collections::{BTreeMap, BTreeSet};

use artidezi_config::Config;
use artidezi_config::model::{AttentionObservation, Forge, PullRequestAction};
use artidezi_contract::time::{SignedDuration, Timestamp};
use artidezi_forge::{
    ForgeAdapter, ForgeError, MergeRequestSummary, ObservedComment, ObservedThread, ReviewState,
};
use artidezi_store::db::SignalUpdate;
use artidezi_store::model::*;

use crate::attention::Classification;
use crate::{Orchestrator, Result};

/// Repositories read in one maintenance tick at most; the rest wait for the next ticks.
const REPOSITORIES_PER_TICK: usize = 4;
/// Threads open at enrollment whose earlier comments are read per pass.
const BACKFILL_PER_PASS: usize = 10;
/// Pull requests whose reviews are read per pass.
const REVIEWS_PER_PASS: usize = 20;
/// Pull requests from bots whose target branch is read individually per pass, when it changed
/// since discovery's listing or the last read reported it.
const TARGETS_PER_PASS: usize = 5;
/// Allowance for the difference between ArtiDezi's clock and the forge's.
const CLOCK_SKEW_SECONDS: i64 = 600;
/// Complete listings in a row that must miss an open thread before it counts as closed. Closing
/// moves a thread's update time, so incremental listings normally report it first.
const MISSING_LISTINGS_FOR_CLOSURE: u8 = 2;
/// Bodies longer than this are not kept; a dashboard's problems come first.
const BODY_LIMIT: usize = 64 * 1024;
/// Configuration problems kept per repository, each capped in length.
const PROBLEM_LIMIT: usize = 5;
const PROBLEM_LENGTH: usize = 200;

/// The default title of Renovate's Dependency Dashboard issue.
pub const DASHBOARD_TITLE: &str = "Dependency Dashboard";
/// Issues in which Renovate asks a person to fix its setup. Their titles are fixed by Renovate.
pub const RENOVATE_ACTION_TITLES: &[&str] = &[
    "Action Required: Fix Renovate Configuration",
    "Action Required: Add missing credentials",
];

/// Signal names, as stored for freshness and coverage.
pub const SIGNAL_THREADS: &str = "threads";
pub const SIGNAL_COMMENTS: &str = "comments";
pub const SIGNAL_REVIEWS: &str = "reviews";
pub const SIGNAL_RENOVATE: &str = "renovate";
/// Target branches of bots' pull requests, which decide whether a handler assesses them.
pub const SIGNAL_TARGETS: &str = "targets";

/// One project's use of a watched repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Watcher {
    pub project: String,
    pub repository_id: String,
    pub branch: String,
    pub people: bool,
    pub renovate: bool,
}

/// A repository attention observes, with every project that watches it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchedRepository {
    pub key: String,
    pub forge: String,
    pub remote: String,
    pub watchers: Vec<Watcher>,
}

pub fn repository_key(forge: &str, remote: &str) -> String {
    format!("{forge}/{}", remote.to_lowercase())
}

/// The repositories of every project's pull request discovery whose project observes people or
/// Renovate, keyed by `repository_key`.
pub fn watched_repositories(config: &Config) -> BTreeMap<String, WatchedRepository> {
    let mut watched: BTreeMap<String, WatchedRepository> = BTreeMap::new();
    for (project, definition) in &config.projects {
        let Some(discovery) = &definition.pull_requests else {
            continue;
        };
        let observe = config.observation_of(project);
        if !observe.people && !observe.renovate {
            continue;
        }
        for repository_id in &discovery.repositories {
            let Some(repository) = definition.repositories.get(repository_id) else {
                continue;
            };
            let key = repository_key(&repository.forge, &repository.remote);
            watched
                .entry(key.clone())
                .or_insert_with(|| WatchedRepository {
                    key,
                    forge: repository.forge.clone(),
                    remote: repository.remote.clone(),
                    watchers: Vec::new(),
                })
                .watchers
                .push(Watcher {
                    project: project.clone(),
                    repository_id: repository_id.clone(),
                    branch: repository.branch.clone(),
                    people: observe.people,
                    renovate: observe.renovate,
                });
        }
    }
    watched
}

/// A spread first run, so that repositories enrolled together do not all read at once.
fn stagger(key: &str, interval: u32) -> SignedDuration {
    let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    SignedDuration::from_secs((hash % u64::from(interval.max(1))) as i64)
}

/// Whether an account acts automatically: the forge marks it, or the configuration names it.
pub fn automation(forge: Option<&Forge>, login: &str, marked: bool) -> bool {
    marked || forge.is_some_and(|forge| forge.automation_login(login))
}

fn renovate_title(title: &str) -> bool {
    let title = title.trim();
    title == DASHBOARD_TITLE || RENOVATE_ACTION_TITLES.contains(&title)
}

/// The earliest a change of state first seen in this listing, such as a reopening or leaving
/// draft, can have happened: after the previous listing, which still showed the old state, and
/// after every update listed before. Listings report a thread's latest update, not when its state
/// changed: an edit after the change, such as a new title, would otherwise move the change past
/// the replies made in between and hide them.
fn transition_at(
    stored: Option<&StoredThread>,
    listed: &ObservedThread,
    repository: &ObservedRepository,
) -> Timestamp {
    let previous_listing = repository
        .threads_listed_at
        .map(|at| at - SignedDuration::from_secs(CLOCK_SKEW_SECONDS));
    [
        stored.map(|thread| thread.updated_at),
        repository.threads_watermark,
        previous_listing,
    ]
    .into_iter()
    .flatten()
    .max()
    .map_or(listed.updated_at, |earliest| {
        earliest.min(listed.updated_at)
    })
}

/// Merges a listed thread into the inventory. `enrolling` marks the first listing, whose open
/// threads are baseline: their past stays silent. So are threads created before people's
/// activity began to be observed. `improvement` marks one of ArtiDezi's improvement issues, read
/// like a bot's pull request. Returns whether anything stored changed.
pub fn ingest_thread(
    stored: Option<&mut StoredThread>,
    listed: &ObservedThread,
    repository: &ObservedRepository,
    enrolling: bool,
    improvement: bool,
) -> Option<StoredThread> {
    let body = renovate_title(&listed.title)
        .then(|| listed.body.chars().take(BODY_LIMIT).collect::<String>());
    let Some(stored) = stored else {
        // Created after enrollment, allowing for clock differences: new, with every reply ahead.
        let enrolled = repository.enrolled_at.max(repository.people_enrolled_at);
        let new = !enrolling
            && enrolled.is_some_and(|enrolled| {
                listed.created_at > enrolled - SignedDuration::from_secs(CLOCK_SKEW_SECONDS)
            });
        let baseline = !new;
        // An older thread first seen open after enrollment was closed then: it was reopened.
        let reopened_at = (!enrolling && baseline && listed.open)
            .then(|| transition_at(None, listed, repository));
        // Commented on before this listing reported it: those comments were not kept.
        let unlisted = repository.unlisted_comments.contains_key(&listed.number);
        return Some(StoredThread {
            repository: repository.key.clone(),
            number: listed.number,
            pull_request: listed.pull_request,
            title: listed.title.clone(),
            author: listed.author.login.clone(),
            author_bot: listed.author.bot,
            open: listed.open,
            merged: listed.merged,
            draft: listed.draft,
            target_branch: None,
            target_read_at: None,
            created_at: listed.created_at,
            updated_at: listed.updated_at,
            closed_at: listed.closed_at,
            comments: listed.comments,
            baseline,
            // A bot's issue, such as a dashboard, gives no item; a bot's pull request, or an
            // improvement issue, may carry a person's request from before enrollment.
            history_known: (listed.author.bot && !listed.pull_request && !improvement)
                || (!unlisted && (new || listed.comments == 0)),
            reopened_at,
            ready_at: None,
            activity: Vec::new(),
            replies_overflow: false,
            reviews_read_at: None,
            reviews_due: false,
            history_due: false,
            missing_from_full: 0,
            read_failures: Default::default(),
            body,
        });
    };
    let before = stored.clone();
    let changed_at = transition_at(Some(stored), listed, repository);
    if listed.open && !stored.open {
        stored.reopened_at = Some(changed_at);
    }
    if stored.pull_request && stored.draft && !listed.draft && listed.open {
        stored.ready_at = Some(changed_at);
    }
    stored.title = listed.title.clone();
    stored.author = listed.author.login.clone();
    stored.author_bot = listed.author.bot;
    stored.open = listed.open;
    stored.merged = listed.merged;
    stored.draft = listed.draft;
    stored.updated_at = stored.updated_at.max(listed.updated_at);
    stored.closed_at = listed.closed_at;
    // Fewer comments than before: one was deleted. Deletions are not listed, so the thread's
    // conversation is read again, and the comment no longer counts.
    if listed.comments < stored.comments && stored.history_known && !stored.replies_overflow {
        stored.history_due = true;
    }
    stored.comments = listed.comments;
    stored.missing_from_full = 0;
    stored.body = body;
    (*stored != before).then(|| stored.clone())
}

/// The ERROR-level configuration problems of a Dependency Dashboard's "Repository Problems"
/// section, as plain capped text.
pub fn dashboard_problems(body: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let mut inside = false;
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            inside = trimmed
                .trim_start_matches('#')
                .trim()
                .eq_ignore_ascii_case("Repository Problems");
            continue;
        }
        if !inside {
            continue;
        }
        let Some(item) = trimmed.strip_prefix("- ") else {
            continue;
        };
        let error = item.contains("ERROR:") || item.starts_with('❌');
        if error && item.to_lowercase().contains("config") {
            let text: String = item
                .trim_start_matches(['❌', ' '])
                .chars()
                .filter(|c| !c.is_control())
                .take(PROBLEM_LENGTH)
                .collect();
            problems.push(text);
            if problems.len() == PROBLEM_LIMIT {
                break;
            }
        }
    }
    problems
}

/// Derives Renovate health from the stored threads of one repository. `is_bot` applies the
/// forge's marks and configured automation accounts. Returns `None` when no dashboard and no
/// configuration issue was found: Renovate's state is unknown, not healthy.
pub fn renovate_health(
    threads: &[StoredThread],
    is_bot: &dyn Fn(&StoredThread) -> bool,
    previous: &RenovateHealth,
    now: Timestamp,
) -> Option<RenovateHealth> {
    let ours = |thread: &&StoredThread| thread.open && !thread.pull_request && is_bot(thread);
    let dashboard = threads
        .iter()
        .filter(ours)
        .filter(|thread| thread.title.trim() == DASHBOARD_TITLE)
        .max_by_key(|thread| thread.updated_at);
    let action = threads
        .iter()
        .filter(ours)
        .filter(|thread| RENOVATE_ACTION_TITLES.contains(&thread.title.trim()))
        .min_by_key(|thread| thread.number);
    if dashboard.is_none() && action.is_none() {
        return None;
    }
    let author = dashboard.or(action).map(|thread| thread.author.as_str());
    // Renovate rewrites its dashboard only when its content changes, so its pull requests count
    // as signs of life too. Closed ones are forgotten after a while, so what was seen of the same
    // account before still counts.
    let same_author = previous
        .author
        .as_deref()
        .zip(author)
        .is_some_and(|(previous, author)| previous.eq_ignore_ascii_case(author));
    let observed = threads
        .iter()
        .filter(|thread| {
            author.is_some_and(|author| thread.author.eq_ignore_ascii_case(author))
                && (thread.pull_request || dashboard.is_some_and(|d| d.number == thread.number))
        })
        .map(|thread| thread.updated_at)
        .max();
    let last_activity_at = observed.max(previous.last_activity_at.filter(|_| same_author));
    let problems = dashboard
        .and_then(|dashboard| dashboard.body.as_deref())
        .map(dashboard_problems)
        .unwrap_or_default();
    let config_error = action.map(|thread| thread.number);
    let failing = config_error.is_some() || !problems.is_empty();
    let config_error_since = failing.then(|| {
        previous
            .config_error_since
            .or_else(|| action.map(|thread| thread.reopened_at.unwrap_or(thread.created_at)))
            .unwrap_or(now)
            .min(now)
    });
    Some(RenovateHealth {
        dashboard: dashboard.map(|thread| thread.number),
        author: author.map(str::to_owned),
        last_activity_at,
        config_error,
        config_error_since,
        problems,
    })
}

/// What decides a thread's item besides the thread itself.
pub struct ThreadContext<'a> {
    pub enrolled_at: Timestamp,
    /// Whether an account acts automatically.
    pub is_bot: &'a dyn Fn(&str, bool) -> bool,
    /// ArtiDezi's own login on this forge: its proposals have items of their own.
    pub artidezi: &'a str,
    /// Pull requests from bots: whether an assessment handler of the project covers it.
    pub covered: bool,
    /// Whether the thread is one of ArtiDezi's improvement issues: a person's reply on it needs an
    /// answer, as on a bot's pull request.
    pub improvement: bool,
    pub unanswered_days: u32,
    pub now: Timestamp,
}

/// A thread's item: what it is about, from when, and whether its author has waited long enough to
/// show it as waiting for a reply. Waiting longer changes only how it is shown, not what it is
/// about, so it does not revise the item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThreadItem {
    pub reason: &'static str,
    pub since: Timestamp,
    pub waiting_for_reply: bool,
}

impl ThreadItem {
    pub fn classification(&self) -> Classification {
        Classification {
            kind: AttentionKind::People,
            reason: self.reason,
            since: self.since,
        }
    }
}

fn people(reason: &'static str, since: Timestamp) -> Option<ThreadItem> {
    Some(ThreadItem {
        reason,
        since,
        waiting_for_reply: false,
    })
}

/// Classifies an observed issue or pull request. Activity before enrollment stays silent; what is
/// still unresolved at enrollment shows as backlog from then on.
pub fn classify_thread(thread: &StoredThread, ctx: &ThreadContext<'_>) -> Option<ThreadItem> {
    let improvement = ctx.improvement && !thread.pull_request;
    if !thread.open || (thread.author.eq_ignore_ascii_case(ctx.artidezi) && !improvement) {
        return None;
    }
    let bot = improvement || (ctx.is_bot)(&thread.author, thread.author_bot);
    // A draft waits for nobody, whoever opened it, and a bot's issue, such as a dashboard, gives
    // nothing.
    if (thread.pull_request && thread.draft) || (bot && !thread.pull_request && !improvement) {
        return None;
    }
    // Until the replies and reviews before enrollment are known, waiting cannot be told from
    // answered.
    let reviews_known =
        !thread.baseline || !thread.pull_request || thread.reviews_read_at.is_some();
    // Nor from part of a conversation too long to keep.
    if !(thread.history_known && reviews_known) || thread.replies_overflow {
        return None;
    }
    // What happened before the latest opening, reopening or leaving draft is over.
    let boundary = thread.boundary();
    let replies = thread.replies(|activity| !(ctx.is_bot)(&activity.login, false));
    if bot {
        // A person spoke on a bot's pull request or an improvement issue; it stays until someone
        // else answers. A request still unanswered at enrollment waits from then. An improvement
        // issue needs nobody otherwise: its fix has items of its own.
        let floor = if thread.baseline {
            ctx.enrolled_at.max(boundary)
        } else {
            boundary
        };
        return match replies.pending {
            Some(run) if run.changes_requested => people("changes_requested", run.since.max(floor)),
            Some(run) => people("bot_comment", run.since.max(floor)),
            None if !ctx.covered && !improvement => people("uncovered_bot", floor),
            None => None,
        };
    }
    let mut waits: Vec<(Timestamp, &'static str)> = Vec::new();
    waits.push((
        thread.created_at,
        match (thread.baseline, thread.pull_request) {
            (true, _) => "backlog",
            (false, true) => "new_pull_request",
            (false, false) => "new_issue",
        },
    ));
    if let Some(at) = thread.reopened_at {
        waits.push((at, "reopened"));
    }
    if let Some(at) = thread.ready_at {
        waits.push((at, "ready_for_review"));
    }
    // Only the latest of opening, reopening and leaving draft starts a wait, unless someone else
    // has replied since.
    waits.retain(|(at, _)| {
        *at >= boundary && replies.answered_at.is_none_or(|answered| *at > answered)
    });
    // The author's first reply since the latest answer, which comes after that answer.
    if let Some(at) = replies.author_since {
        waits.push((at, "comment"));
    }
    let (since, trigger) = waits.into_iter().min_by_key(|(at, _)| *at)?;
    let unanswered = SignedDuration::from_secs(i64::from(ctx.unanswered_days) * 86_400);
    if since <= ctx.enrolled_at || trigger == "backlog" {
        // Backlog waits from enrollment, as far as ArtiDezi can tell.
        return Some(ThreadItem {
            reason: "backlog",
            since: ctx.enrolled_at,
            waiting_for_reply: ctx.now - ctx.enrolled_at >= unanswered,
        });
    }
    let waiting_for_reply = ctx.now - since >= unanswered;
    let reason = match trigger {
        // The author's own comment needs nobody until it has waited.
        "comment" if !waiting_for_reply => return None,
        "comment" => "unanswered",
        reason => reason,
    };
    Some(ThreadItem {
        reason,
        since,
        waiting_for_reply,
    })
}

/// Whether a pull request from a bot is assessed by one of the project's handlers. A target
/// branch not reported yet counts as the configured one.
pub fn handler_covers(config: &Config, watcher: &Watcher, thread: &StoredThread) -> bool {
    let Some(discovery) = config
        .projects
        .get(&watcher.project)
        .and_then(|project| project.pull_requests.as_ref())
    else {
        return false;
    };
    thread
        .target_branch
        .as_deref()
        .is_none_or(|branch| branch == watcher.branch)
        && discovery
            .handlers
            .iter()
            .find(|handler| handler.matches_pull_request(&thread.author, &thread.title))
            .is_some_and(|handler| handler.action == PullRequestAction::Assess)
}

/// What a thread's failed read was: its history, its reviews or its target branch.
const READ_COMMENTS: &str = "comments";
const READ_REVIEWS: &str = "reviews";
const READ_TARGET: &str = "target";

/// Whether a failed read of one thread says the forge cannot be read now, so the repository's
/// other reads of that kind wait for the next pass. Other failures concern that thread alone,
/// such as a conversation too large to read.
fn stops_reads(error: &ForgeError) -> bool {
    matches!(
        error,
        ForgeError::AuthenticationRejected
            | ForgeError::RetryAfter { .. }
            | ForgeError::Unsupported(_)
            | ForgeError::Temporary(_)
    )
}

/// The thread with a failed read noted, unless the failure concerns the forge's credentials or
/// limits rather than this thread. Each failure in a row doubles the wait before the next try,
/// from one observation interval up to the complete-listing interval, and a thread waiting for
/// its retry lets the others be read.
fn read_failed(
    thread: &StoredThread,
    read: &str,
    error: &ForgeError,
    now: Timestamp,
    settings: AttentionObservation,
) -> Option<StoredThread> {
    if stops_reads(error) && !matches!(error, ForgeError::Temporary(_)) {
        return None;
    }
    let mut thread = thread.clone();
    let failures = thread
        .read_failures
        .get(read)
        .map_or(0, |failure| failure.failures)
        .saturating_add(1);
    let wait = u64::from(settings.interval_seconds.max(1))
        .saturating_mul(1 << (failures - 1).min(16))
        .min(u64::from(settings.full_reconciliation_seconds.max(1)));
    thread.read_failures.insert(
        read.to_owned(),
        ReadFailure {
            failures,
            retry_at: now + SignedDuration::from_secs(wait as i64),
            detail: error.to_string().chars().take(200).collect(),
        },
    );
    Some(thread)
}

/// Names a thread among `behind` whose `read` keeps failing, for a signal's detail.
fn failing_reads(behind: &[&StoredThread], read: &str) -> String {
    let failing: Vec<(u64, &ReadFailure)> = behind
        .iter()
        .filter_map(|thread| Some((thread.number, thread.read_failures.get(read)?)))
        .collect();
    match failing.first() {
        None => String::new(),
        Some((number, failure)) => format!(
            "; {} keep failing, such as #{number}: {}",
            failing.len(),
            failure.detail
        ),
    }
}

/// A conversation comment as a reply.
fn comment_reply(comment: &ObservedComment) -> ThreadActivity {
    ThreadActivity {
        id: comment.id,
        review: false,
        at: comment.created_at,
        login: comment.author.login.clone(),
        changes_requested: false,
    }
}

/// Names open threads among `threads` whose conversation was too long to keep, for a signal's
/// detail: they give no item.
fn overflowing<'a>(threads: impl Iterator<Item = &'a StoredThread>) -> Option<String> {
    let numbers: Vec<u64> = threads
        .filter(|thread| thread.open && thread.replies_overflow)
        .map(|thread| thread.number)
        .collect();
    let first = numbers.first()?;
    Some(format!(
        "{} threads have more than {} replies from people and give no item, such as #{first}",
        numbers.len(),
        StoredThread::REPLY_LIMIT
    ))
}

/// Starts observing people's activity in a repository, as enrollment does: what happened before
/// stays silent and what is unresolved then becomes backlog. Enrollment's own listing has just
/// set every thread up so. Later, when a project starts observing people again, nothing read
/// before counts: the comments made meanwhile are not read, since there may be more than one
/// listing can report; every stored thread becomes baseline, and the history and reviews of open
/// ones are read again, a few per pass.
fn enroll_people(
    pass: &mut Pass,
    enrolling: bool,
    is_bot: &dyn Fn(&str, bool) -> bool,
    now: Timestamp,
) {
    pass.repository.people_enrolled_at = Some(now);
    pass.people_enrolled = true;
    if enrolling {
        return;
    }
    pass.repository.comments_watermark = Some(now - SignedDuration::from_secs(CLOCK_SKEW_SECONDS));
    pass.repository.unlisted_comments.clear();
    let numbers: Vec<u64> = pass.threads.keys().copied().collect();
    for number in numbers {
        let mut thread = pass.threads[&number].clone();
        thread.baseline = true;
        thread.history_known =
            !conversation(&thread, &pass.improvements, is_bot) || thread.comments == 0;
        thread.history_due = false;
        thread.activity = Vec::new();
        thread.replies_overflow = false;
        thread.reviews_read_at = None;
        thread.reviews_due = false;
        thread.read_failures.remove(READ_COMMENTS);
        thread.read_failures.remove(READ_REVIEWS);
        if thread != pass.threads[&number] {
            pass.put(thread);
        }
    }
}

fn failure(signal: &'static str, error: &ForgeError) -> SignalUpdate {
    let status = match error {
        ForgeError::Unsupported(_) => SignalStatus::Unsupported,
        _ => SignalStatus::Failing,
    };
    let detail: String = error.to_string().chars().take(300).collect();
    SignalUpdate::new(signal, status, Some(detail))
}

/// One pass over one repository: what to store.
struct Pass {
    repository: ObservedRepository,
    threads: BTreeMap<u64, StoredThread>,
    changed: BTreeSet<u64>,
    signals: Vec<SignalUpdate>,
    /// People's activity was enrolled in this pass: the `comments` and `reviews` signals restart
    /// their enrollment.
    people_enrolled: bool,
    /// The numbers of ArtiDezi's improvement issues in the repository.
    improvements: BTreeSet<u64>,
}

impl Pass {
    fn put(&mut self, thread: StoredThread) {
        self.changed.insert(thread.number);
        self.threads.insert(thread.number, thread);
    }
}

/// Whether people's conversation on a thread counts: every pull request and every issue but a
/// bot's, such as a dashboard. ArtiDezi's improvement issues count, like its pull requests.
fn conversation(
    thread: &StoredThread,
    improvements: &BTreeSet<u64>,
    is_bot: &dyn Fn(&str, bool) -> bool,
) -> bool {
    thread.pull_request
        || improvements.contains(&thread.number)
        || !is_bot(&thread.author, thread.author_bot)
}

impl Orchestrator {
    /// The numbers of ArtiDezi's improvement issues, by observed repository key. A number of a
    /// row whose forge is now another instance names another issue there, or none, so it counts
    /// for nothing.
    fn improvement_numbers(&self) -> Result<BTreeMap<String, BTreeSet<u64>>> {
        let mut numbers: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
        let mut policies: BTreeMap<String, artidezi_config::ResolvedProjectPolicy> =
            BTreeMap::new();
        for row in self.db.improvement_issue_numbers()? {
            if !policies.contains_key(&row.task_id) {
                let assessment = self.db.get_task(&row.task_id)?;
                policies.insert(
                    row.task_id.clone(),
                    crate::instance_guard::frozen_policy(&assessment)?,
                );
            }
            if crate::instance_guard::instance_changed(
                &self.config,
                &policies[&row.task_id],
                &row.repository_id,
                &row.forge,
            )
            .is_some()
            {
                continue;
            }
            numbers
                .entry(repository_key(&row.forge, &row.remote))
                .or_default()
                .insert(row.number);
        }
        Ok(numbers)
    }
}

impl Orchestrator {
    /// Reads due watched repositories, a few per call, and forgets repositories no project
    /// watches any more. Runs while automatic work is paused. Returns errors to report.
    pub fn observe_repositories_at(&mut self, now: Timestamp) -> Result<Vec<String>> {
        let watched = watched_repositories(&self.config);
        let stored: BTreeMap<String, ObservedRepository> = self
            .db
            .list_observed_repositories()?
            .into_iter()
            .map(|repository| (repository.key.clone(), repository))
            .collect();
        for key in stored.keys().filter(|key| !watched.contains_key(*key)) {
            self.db.forget_observed_repository(key)?;
        }
        let interval = self.config.instance.attention.observation.interval_seconds;
        let mut due: Vec<ObservedRepository> = Vec::new();
        for (key, watch) in &watched {
            match stored.get(key) {
                Some(repository) if repository.next_at > now => {}
                Some(repository) => due.push(repository.clone()),
                // A new repository is read soon, at a spread time.
                None => {
                    let repository = ObservedRepository {
                        key: key.clone(),
                        forge: watch.forge.clone(),
                        remote: watch.remote.clone(),
                        enrolled_at: None,
                        next_at: now + stagger(key, interval.min(120)),
                        threads_watermark: None,
                        threads_listed_at: None,
                        comments_watermark: None,
                        last_full_at: None,
                        renovate_checked_at: None,
                        renovate: RenovateHealth::default(),
                        unlisted_comments: Default::default(),
                        people_enrolled_at: None,
                    };
                    self.db.save_observation(&repository, &[], &[], now)?;
                    if repository.next_at <= now {
                        due.push(repository);
                    }
                }
            }
        }
        due.sort_by_key(|repository| repository.next_at);
        let mut errors = Vec::new();
        for repository in due.into_iter().take(REPOSITORIES_PER_TICK) {
            let watch = &watched[&repository.key];
            if let Err(error) = self.observe_repository(repository, watch, now, &mut errors) {
                errors.push(format!("observation {}: {error}", watch.key));
            }
        }
        self.persist_forge_backoffs()?;
        Ok(errors)
    }

    fn observe_repository(
        &self,
        repository: ObservedRepository,
        watch: &WatchedRepository,
        now: Timestamp,
        errors: &mut Vec<String>,
    ) -> Result<()> {
        let settings = self.config.instance.attention.observation;
        let forge_config = self.config.forges.get(&watch.forge).cloned();
        let threads: BTreeMap<u64, StoredThread> = self
            .db
            .list_observed_threads(Some(&repository.key))?
            .into_iter()
            .map(|thread| (thread.number, thread))
            .collect();
        let mut pass = Pass {
            repository,
            threads,
            changed: BTreeSet::new(),
            signals: Vec::new(),
            people_enrolled: false,
            improvements: self
                .improvement_numbers()?
                .remove(&watch.key)
                .unwrap_or_default(),
        };
        pass.repository.next_at =
            now + SignedDuration::from_secs(i64::from(settings.interval_seconds));
        let forge = match self.forge(&watch.forge) {
            Ok(forge) => forge,
            Err(error) => {
                // A backoff or an unknown forge: try again next interval, keep the evidence.
                self.db.save_observation(
                    &pass.repository,
                    &[],
                    &[SignalUpdate::new(
                        SIGNAL_THREADS,
                        SignalStatus::Failing,
                        Some(error.to_string()),
                    )],
                    now,
                )?;
                return Err(error);
            }
        };
        let is_bot = |login: &str, marked: bool| automation(forge_config.as_ref(), login, marked);
        if !forge.observation_support().threads {
            let detail = Some("this forge adapter does not observe issues".to_owned());
            pass.signals = [
                SIGNAL_THREADS,
                SIGNAL_COMMENTS,
                SIGNAL_REVIEWS,
                SIGNAL_TARGETS,
                SIGNAL_RENOVATE,
            ]
            .into_iter()
            .map(|signal| SignalUpdate::new(signal, SignalStatus::Unsupported, detail.clone()))
            .collect();
            // Nothing will change by asking often.
            pass.repository.next_at =
                now + SignedDuration::from_secs(i64::from(settings.full_reconciliation_seconds));
            return self.save_pass(pass, now);
        }
        let remote = watch.remote.clone();
        let enrolling = pass.repository.enrolled_at.is_none();
        let mut full = enrolling
            || pass.repository.last_full_at.is_none_or(|last| {
                (now - last).as_secs() >= i64::from(settings.full_reconciliation_seconds)
            });

        // 1. Issues and pull requests: complete open listing, or incremental from the watermark.
        let since = if full {
            None
        } else {
            pass.repository.threads_watermark
        };
        // An incremental listing too large for one read, such as after a long outage, would be
        // refused again on every pass: the complete open listing replaces it once.
        let mut caught_up = None;
        let listing = match forge.list_threads(&remote, since) {
            Err(ForgeError::TooLarge(detail)) if since.is_some() => {
                errors.push(format!(
                    "observation {}: {detail}; listing every open issue and pull request instead",
                    watch.key
                ));
                caught_up = since;
                full = true;
                forge.list_threads(&remote, None)
            }
            listing => listing,
        };
        let listed = match listing {
            Ok(listed) => listed,
            Err(error) => {
                pass.signals.push(failure(SIGNAL_THREADS, &error));
                if matches!(error, ForgeError::Unsupported(_)) {
                    for signal in [
                        SIGNAL_COMMENTS,
                        SIGNAL_REVIEWS,
                        SIGNAL_TARGETS,
                        SIGNAL_RENOVATE,
                    ] {
                        pass.signals.push(failure(signal, &error));
                    }
                }
                // Missing credentials or permissions do not come back by asking often, nor does a
                // complete listing shrink soon.
                if matches!(error, ForgeError::Unsupported(_) | ForgeError::TooLarge(_)) {
                    pass.repository.next_at = now
                        + SignedDuration::from_secs(i64::from(
                            settings.full_reconciliation_seconds,
                        ));
                }
                errors.push(format!("observation {}: {error}", watch.key));
                return self.save_pass(pass, now);
            }
        };
        if enrolling {
            pass.repository.enrolled_at = Some(now);
            // Comments made from now on arrive incrementally; earlier ones through the backfill.
            pass.repository.comments_watermark =
                Some(now - SignedDuration::from_secs(CLOCK_SKEW_SECONDS));
        }
        let listed_numbers: BTreeSet<u64> = listed.iter().map(|thread| thread.number).collect();
        let mut renovate_changed = false;
        for thread in &listed {
            let changed = ingest_thread(
                pass.threads.get_mut(&thread.number),
                thread,
                &pass.repository,
                enrolling,
                !thread.pull_request && pass.improvements.contains(&thread.number),
            );
            pass.repository.unlisted_comments.remove(&thread.number);
            if let Some(changed) = changed {
                renovate_changed |= renovate_title(&changed.title);
                pass.put(changed);
            }
        }
        // Changes this listing did not show happen after it.
        pass.repository.threads_listed_at = Some(now);
        // A complete listing reports only open threads: had it moved the watermark, a thread
        // closed before the newest update it reported would never be listed closed. Only
        // enrollment and incremental listings move it.
        let newest = listed.iter().map(|thread| thread.updated_at).max();
        let skewed_now = now - SignedDuration::from_secs(CLOCK_SKEW_SECONDS);
        pass.repository.threads_watermark = match (pass.repository.threads_watermark, newest) {
            // Replacing an incremental listing too large to read, the complete listing moves the
            // watermark past the changes it stood for. Threads closed meanwhile are not listed
            // again: missing from this and the next complete listing, which is due next pass,
            // they count as closed.
            _ if caught_up.is_some() => newest.max(Some(skewed_now)),
            (Some(old), _) if full && !enrolling => Some(old),
            (Some(old), Some(new)) => Some(old.max(new)),
            (old, new) => new.or(old).or(Some(skewed_now)),
        };
        if full {
            pass.repository.last_full_at = caught_up.is_none().then_some(now);
            if !enrolling {
                let missing: Vec<u64> = pass
                    .threads
                    .values()
                    .filter(|thread| thread.open && !listed_numbers.contains(&thread.number))
                    .map(|thread| thread.number)
                    .collect();
                for number in missing {
                    let mut thread = pass.threads[&number].clone();
                    thread.missing_from_full += 1;
                    if thread.missing_from_full >= MISSING_LISTINGS_FOR_CLOSURE {
                        thread.open = false;
                        thread.closed_at = Some(now);
                    }
                    pass.put(thread);
                }
                // Reviews of open pull requests are read again in the coming passes. What was read
                // before stays evidence until then, so their items stay as they are.
                let open_pulls: Vec<u64> = pass
                    .threads
                    .values()
                    .filter(|thread| {
                        thread.open
                            && thread.pull_request
                            && thread.reviews_read_at.is_some()
                            && !thread.reviews_due
                    })
                    .map(|thread| thread.number)
                    .collect();
                for number in open_pulls {
                    let mut thread = pass.threads[&number].clone();
                    thread.reviews_due = true;
                    pass.put(thread);
                }
            }
        }
        // 2–5. People's activity: only what some watching project shows.
        if watch.watchers.iter().any(|watcher| watcher.people) {
            if pass.repository.people_enrolled_at.is_none() {
                enroll_people(&mut pass, enrolling, &is_bot, now);
            }
            self.read_people(&mut pass, forge, watch, &is_bot, now, errors);
        } else {
            // Nothing is kept current meanwhile: observing people again enrolls them afresh.
            pass.repository.people_enrolled_at = None;
            for signal in [SIGNAL_COMMENTS, SIGNAL_REVIEWS, SIGNAL_TARGETS] {
                pass.signals.push(SignalUpdate::new(
                    signal,
                    SignalStatus::NotObserved,
                    Some("no project watching this repository observes people".to_owned()),
                ));
            }
        }

        // 6. Renovate health, from the inventory, at its slow cadence or when its issues changed.
        let renovate_due = renovate_changed
            || full
            || pass.repository.renovate_checked_at.is_none_or(|last| {
                (now - last).as_secs() >= i64::from(settings.renovate_interval_seconds)
            });
        if renovate_due {
            let threads: Vec<StoredThread> = pass.threads.values().cloned().collect();
            let is_bot_thread = |thread: &StoredThread| is_bot(&thread.author, thread.author_bot);
            pass.repository.renovate_checked_at = Some(now);
            match renovate_health(&threads, &is_bot_thread, &pass.repository.renovate, now) {
                Some(health) => {
                    pass.repository.renovate = health;
                    pass.signals.push(SignalUpdate::new(
                        SIGNAL_RENOVATE,
                        SignalStatus::Current,
                        None,
                    ));
                }
                None => {
                    // The activity seen stays, should the dashboard come back.
                    let previous = std::mem::take(&mut pass.repository.renovate);
                    pass.repository.renovate = RenovateHealth {
                        author: previous.author,
                        last_activity_at: previous.last_activity_at,
                        ..RenovateHealth::default()
                    };
                    pass.signals.push(SignalUpdate::new(
                        SIGNAL_RENOVATE,
                        SignalStatus::Unknown,
                        Some(format!(
                            "no open “{DASHBOARD_TITLE}” issue from an automation account"
                        )),
                    ));
                }
            }
        }
        pass.signals.push(SignalUpdate::new(
            SIGNAL_THREADS,
            SignalStatus::Current,
            caught_up.map(|since| {
                format!(
                    "the issues and pull requests updated since {since} were more than one \
                     listing reports; every open one was listed instead"
                )
            }),
        ));
        self.save_pass(pass, now)
    }

    /// Reads what classifying people's activity needs: comments, the history of threads from
    /// before enrollment, reviews and the target branches of bots' pull requests. Without a
    /// project that observes people none of it is read; observing them again enrolls them afresh
    /// (see [`enroll_people`]).
    fn read_people(
        &self,
        pass: &mut Pass,
        forge: &dyn ForgeAdapter,
        watch: &WatchedRepository,
        is_bot: &dyn Fn(&str, bool) -> bool,
        now: Timestamp,
        errors: &mut Vec<String>,
    ) {
        let settings = self.config.instance.attention.observation;
        let remote = watch.remote.as_str();
        let enrolled_at = pass.repository.people_enrolled_at.unwrap_or(now);

        // 2. Conversation comments since the comment watermark.
        let comments_since = pass
            .repository
            .comments_watermark
            .unwrap_or(enrolled_at - SignedDuration::from_secs(CLOCK_SKEW_SECONDS));
        let mut comments_note = None;
        match forge.list_comments_since(remote, comments_since) {
            Ok(comments) => {
                // Each thread's replies are recorded together, whatever order the forge lists.
                let mut replies: BTreeMap<u64, Vec<ThreadActivity>> = BTreeMap::new();
                for comment in &comments {
                    if is_bot(&comment.author.login, comment.author.bot) {
                        continue;
                    }
                    if !pass.threads.contains_key(&comment.number) {
                        // Its thread was opened or changed after the listing: the watermark moves
                        // past this comment, so its whole conversation is read once it is listed.
                        let seen = pass
                            .repository
                            .unlisted_comments
                            .entry(comment.number)
                            .or_insert(comment.created_at);
                        *seen = (*seen).max(comment.created_at);
                        continue;
                    }
                    replies
                        .entry(comment.number)
                        .or_default()
                        .push(comment_reply(comment));
                }
                for (number, replies) in replies {
                    let mut thread = pass.threads[&number].clone();
                    thread.record_all(replies);
                    if thread != pass.threads[&number] {
                        pass.put(thread);
                    }
                }
                // A thread that no listing reported for this long is closed and was not listed
                // again; its comments do not matter.
                let forget = now
                    - SignedDuration::from_secs(
                        2 * i64::from(settings.full_reconciliation_seconds),
                    );
                pass.repository
                    .unlisted_comments
                    .retain(|_, seen| *seen >= forget);
                if let Some(newest) = comments.iter().map(|comment| comment.updated_at).max() {
                    pass.repository.comments_watermark = Some(comments_since.max(newest));
                } else {
                    pass.repository.comments_watermark = Some(comments_since);
                }
            }
            Err(ForgeError::TooLarge(detail)) => {
                // Asking again would be refused on every pass. A comment moves its thread's update
                // time, so the threads updated since the watermark have each conversation read
                // again, a few per pass, and the listing continues from now. Meanwhile what was
                // read stays evidence, so their items stay.
                let threshold = comments_since - SignedDuration::from_secs(CLOCK_SKEW_SECONDS);
                let reread: Vec<u64> = pass
                    .threads
                    .values()
                    .filter(|thread| {
                        thread.open
                            && thread.history_known
                            && !thread.history_due
                            && !thread.replies_overflow
                            && thread.updated_at >= threshold
                            && conversation(thread, &pass.improvements, is_bot)
                    })
                    .map(|thread| thread.number)
                    .collect();
                for &number in &reread {
                    let mut thread = pass.threads[&number].clone();
                    thread.history_due = true;
                    pass.put(thread);
                }
                pass.repository.comments_watermark =
                    Some(now - SignedDuration::from_secs(CLOCK_SKEW_SECONDS));
                let note = format!(
                    "the comments since {comments_since} were more than one listing reports; \
                     {} open threads updated since are read again",
                    reread.len()
                );
                errors.push(format!(
                    "observation {} comments: {detail}; {note}",
                    watch.key
                ));
                comments_note = Some(note);
            }
            Err(error) => {
                errors.push(format!("observation {} comments: {error}", watch.key));
                pass.signals.push(failure(SIGNAL_COMMENTS, &error));
            }
        }

        // 3. History of threads open at enrollment, a few per pass, and conversations read again.
        // A bot's issue, such as a dashboard, needs none.
        let improvements = pass.improvements.clone();
        let needs_history = |thread: &StoredThread| {
            thread.open
                && (!thread.history_known || thread.history_due)
                && conversation(thread, &improvements, is_bot)
        };
        // Threads opened since enrollment first: they are new, and only missed a comment. Threads
        // read again come after every thread whose history is unknown, since they still have
        // their items. Threads whose reads failed wait for their retry, then come last.
        let mut backfill: Vec<&StoredThread> = pass
            .threads
            .values()
            .filter(|thread| needs_history(thread) && thread.read_due(READ_COMMENTS, now))
            .collect();
        backfill.sort_by_key(|thread| {
            (
                thread.read_failures.contains_key(READ_COMMENTS),
                thread.history_known,
                thread.baseline,
                thread.number,
            )
        });
        let backfill: Vec<u64> = backfill
            .into_iter()
            .map(|thread| thread.number)
            .take(BACKFILL_PER_PASS)
            .collect();
        for number in backfill {
            match forge.list_thread_comments(remote, number) {
                Ok(comments) => {
                    let mut thread = pass.threads[&number].clone();
                    thread.replace_comments(
                        comments
                            .iter()
                            .filter(|comment| !is_bot(&comment.author.login, comment.author.bot))
                            .map(comment_reply),
                    );
                    thread.history_known = true;
                    thread.history_due = false;
                    thread.read_failures.remove(READ_COMMENTS);
                    pass.put(thread);
                }
                Err(error) => {
                    errors.push(format!("observation {} #{number}: {error}", watch.key));
                    if let Some(thread) =
                        read_failed(&pass.threads[&number], READ_COMMENTS, &error, now, settings)
                    {
                        pass.put(thread);
                    }
                    if stops_reads(&error) {
                        pass.signals
                            .retain(|signal| signal.signal != SIGNAL_COMMENTS);
                        pass.signals.push(failure(SIGNAL_COMMENTS, &error));
                        break;
                    }
                }
            }
        }
        if !pass
            .signals
            .iter()
            .any(|signal| signal.signal == SIGNAL_COMMENTS)
        {
            let behind: Vec<&StoredThread> = pass
                .threads
                .values()
                .filter(|thread| needs_history(thread))
                .collect();
            let mut detail: Vec<String> = comments_note.into_iter().collect();
            if !behind.is_empty() {
                let unknown = behind.iter().filter(|thread| !thread.history_known).count();
                let mut reading = Vec::new();
                if unknown > 0 {
                    reading.push(format!("{unknown} threads from before enrollment to read"));
                }
                if unknown < behind.len() {
                    reading.push(format!("{} threads to read again", behind.len() - unknown));
                }
                detail.push(format!(
                    "{}{}",
                    reading.join(", "),
                    failing_reads(&behind, READ_COMMENTS)
                ));
            }
            detail.extend(overflowing(pass.threads.values()));
            pass.signals.push(SignalUpdate::new(
                SIGNAL_COMMENTS,
                if behind.is_empty() {
                    SignalStatus::Current
                } else {
                    SignalStatus::CatchingUp
                },
                (!detail.is_empty()).then(|| detail.join("; ")),
            ));
        }

        // 4. Reviews of open pull requests that changed since their reviews were last read, or that
        // a complete listing marked: changed ones first, newest first, and those whose reads
        // failed once their retry is due, last.
        let reviews_stale = |thread: &StoredThread| {
            thread.open
                && thread.pull_request
                && !thread.draft
                && (thread.reviews_read_at != Some(thread.updated_at) || thread.reviews_due)
        };
        let mut stale_reviews: Vec<&StoredThread> = pass
            .threads
            .values()
            .filter(|thread| reviews_stale(thread) && thread.read_due(READ_REVIEWS, now))
            .collect();
        stale_reviews.sort_by_key(|thread| {
            (
                thread.read_failures.contains_key(READ_REVIEWS),
                thread.reviews_read_at == Some(thread.updated_at),
                std::cmp::Reverse(thread.updated_at),
            )
        });
        let stale_reviews: Vec<u64> = stale_reviews
            .into_iter()
            .take(REVIEWS_PER_PASS)
            .map(|thread| thread.number)
            .collect();
        let mut reviews_status = None;
        for number in stale_reviews {
            match forge.list_reviews(remote, number) {
                Ok(reviews) => {
                    // The listing reports every review: dismissed ones no longer count.
                    let mut thread = pass.threads[&number].clone();
                    thread.replace_reviews(reviews.into_iter().filter_map(|review| {
                        if is_bot(&review.author_login, review.author_bot)
                            || review.state == ReviewState::Dismissed
                        {
                            return None;
                        }
                        Some(ThreadActivity {
                            id: review.id,
                            review: true,
                            at: review.submitted_at?,
                            login: review.author_login,
                            changes_requested: review.state == ReviewState::ChangesRequested,
                        })
                    }));
                    thread.reviews_read_at = Some(thread.updated_at);
                    thread.reviews_due = false;
                    thread.read_failures.remove(READ_REVIEWS);
                    pass.put(thread);
                }
                Err(error) => {
                    errors.push(format!(
                        "observation {} #{number} reviews: {error}",
                        watch.key
                    ));
                    if let Some(thread) =
                        read_failed(&pass.threads[&number], READ_REVIEWS, &error, now, settings)
                    {
                        pass.put(thread);
                    }
                    if stops_reads(&error) {
                        reviews_status = Some(failure(SIGNAL_REVIEWS, &error));
                        break;
                    }
                }
            }
        }
        pass.signals.push(reviews_status.unwrap_or_else(|| {
            let behind: Vec<&StoredThread> =
                pass.threads.values().filter(|t| reviews_stale(t)).collect();
            if behind.is_empty() {
                SignalUpdate::new(SIGNAL_REVIEWS, SignalStatus::Current, None)
            } else {
                SignalUpdate::new(
                    SIGNAL_REVIEWS,
                    SignalStatus::CatchingUp,
                    Some(format!(
                        "{} pull requests' reviews to read{}",
                        behind.len(),
                        failing_reads(&behind, READ_REVIEWS)
                    )),
                )
            }
        }));

        // 5. Target branches of open bot pull requests updated since their target was last read,
        // which may have retargeted them, newest first. Discovery shares its listing's, but
        // discovery stops while automatic work is paused; observation does not.
        let target_stale = |thread: &StoredThread| {
            thread.open
                && thread.pull_request
                && thread.target_read_at != Some(thread.updated_at)
                && is_bot(&thread.author, thread.author_bot)
        };
        let mut targets: Vec<&StoredThread> = pass
            .threads
            .values()
            .filter(|thread| target_stale(thread) && thread.read_due(READ_TARGET, now))
            .collect();
        targets.sort_by_key(|thread| {
            (
                thread.read_failures.contains_key(READ_TARGET),
                thread.target_branch.is_some(),
                std::cmp::Reverse(thread.updated_at),
            )
        });
        let targets: Vec<u64> = targets
            .into_iter()
            .map(|thread| thread.number)
            .take(TARGETS_PER_PASS)
            .collect();
        let mut targets_status = None;
        for number in targets {
            match forge.pull_request_target(remote, number) {
                Ok(target) => {
                    let mut thread = pass.threads[&number].clone();
                    thread.target_branch = Some(target);
                    thread.target_read_at = Some(thread.updated_at);
                    thread.read_failures.remove(READ_TARGET);
                    pass.put(thread);
                }
                Err(error) => {
                    errors.push(format!(
                        "observation {} #{number} target: {error}",
                        watch.key
                    ));
                    if let Some(thread) =
                        read_failed(&pass.threads[&number], READ_TARGET, &error, now, settings)
                    {
                        pass.put(thread);
                    }
                    if stops_reads(&error) {
                        targets_status = Some(failure(SIGNAL_TARGETS, &error));
                        break;
                    }
                }
            }
        }
        // Until read, a bot's pull request counts as targeting the configured branch, so coverage
        // waits for every one.
        pass.signals.push(targets_status.unwrap_or_else(|| {
            let behind: Vec<&StoredThread> =
                pass.threads.values().filter(|t| target_stale(t)).collect();
            if behind.is_empty() {
                SignalUpdate::new(SIGNAL_TARGETS, SignalStatus::Current, None)
            } else {
                SignalUpdate::new(
                    SIGNAL_TARGETS,
                    SignalStatus::CatchingUp,
                    Some(format!(
                        "{} bot pull requests' target branches to read{}",
                        behind.len(),
                        failing_reads(&behind, READ_TARGET)
                    )),
                )
            }
        }));
    }

    fn save_pass(&self, mut pass: Pass, now: Timestamp) -> Result<()> {
        if pass.people_enrolled {
            for update in &mut pass.signals {
                update.enrolled |=
                    [SIGNAL_COMMENTS, SIGNAL_REVIEWS, SIGNAL_TARGETS].contains(&update.signal);
            }
        }
        let changed: Vec<StoredThread> = pass
            .changed
            .iter()
            .filter_map(|number| pass.threads.get(number).cloned())
            .collect();
        self.db
            .save_observation(&pass.repository, &changed, &pass.signals, now)?;
        Ok(())
    }

    /// Records the target branches and draft states of discovery's complete open pull request
    /// listing, so observation does not have to read them again.
    pub(crate) fn share_open_pull_listing(
        &mut self,
        forge: &str,
        remote: &str,
        listed: &[MergeRequestSummary],
        now: Timestamp,
    ) -> Result<()> {
        let key = repository_key(forge, remote);
        let Some(repository) = self
            .db
            .list_observed_repositories()?
            .into_iter()
            .find(|repository| repository.key == key && repository.enrolled_at.is_some())
        else {
            return Ok(());
        };
        let mut changed = Vec::new();
        for mut thread in self.db.list_observed_threads(Some(&key))? {
            let Some(pull) = listed.iter().find(|pull| pull.number == thread.number) else {
                continue;
            };
            // Current as of now, so at least as of the update time stored.
            if thread.pull_request
                && (thread.target_branch.as_deref() != Some(&pull.target_branch)
                    || thread.target_read_at != Some(thread.updated_at))
            {
                thread.target_branch = Some(pull.target_branch.clone());
                thread.target_read_at = Some(thread.updated_at);
                changed.push(thread);
            }
        }
        if !changed.is_empty() {
            self.db.save_observation(&repository, &changed, &[], now)?;
        }
        Ok(())
    }

    /// Attention observations of the observed repositories, from the database only.
    pub(crate) fn observation_items(
        &self,
        now: Timestamp,
    ) -> Result<Vec<(String, String, Classification, AttentionDetails)>> {
        let watched = watched_repositories(&self.config);
        let repositories: BTreeMap<String, ObservedRepository> = self
            .db
            .list_observed_repositories()?
            .into_iter()
            .map(|repository| (repository.key.clone(), repository))
            .collect();
        let mut threads: BTreeMap<String, Vec<StoredThread>> = BTreeMap::new();
        for thread in self.db.list_observed_threads(None)? {
            threads
                .entry(thread.repository.clone())
                .or_default()
                .push(thread);
        }
        let stale_days = self
            .config
            .instance
            .attention
            .observation
            .renovate_stale_days;
        let improvements = self.improvement_numbers()?;
        let mut items = Vec::new();
        for (key, watch) in &watched {
            let Some(repository) = repositories.get(key) else {
                continue;
            };
            let Some(enrolled_at) = repository.enrolled_at else {
                continue;
            };
            // People's activity counts from when it began to be observed, once it has.
            let people_enrolled_at = repository.people_enrolled_at;
            let forge = self.config.forges.get(&watch.forge);
            let web = forge.map_or("", |forge| forge.web_root());
            let remote_path = watch.remote.clone();
            let is_bot = |login: &str, marked: bool| automation(forge, login, marked);
            let artidezi = forge.map_or("", |forge| forge.bot_login.as_str());
            for watcher in &watch.watchers {
                if watcher.people
                    && let Some(people_enrolled_at) = people_enrolled_at
                {
                    for thread in threads.get(key).into_iter().flatten() {
                        let ctx = ThreadContext {
                            enrolled_at: people_enrolled_at,
                            is_bot: &is_bot,
                            artidezi,
                            covered: handler_covers(&self.config, watcher, thread),
                            improvement: improvements
                                .get(key)
                                .is_some_and(|numbers| numbers.contains(&thread.number)),
                            unanswered_days: self.config.unanswered_days(&watcher.project),
                            now,
                        };
                        let Some(found) = classify_thread(thread, &ctx) else {
                            continue;
                        };
                        items.push((
                            format!(
                                "people:{}/{}#{}",
                                watcher.project, watcher.repository_id, thread.number
                            ),
                            watcher.project.clone(),
                            found.classification(),
                            AttentionDetails {
                                label: format!("{remote_path} #{}", thread.number),
                                waiting_for_reply: found.waiting_for_reply,
                                untrusted_title: thread.title.clone(),
                                forge_url: forge.map(|forge| {
                                    forge.thread_web_url(
                                        &remote_path,
                                        thread.number,
                                        thread.pull_request,
                                    )
                                }),
                                forge_issue: !thread.pull_request,
                                ..AttentionDetails::default()
                            },
                        ));
                    }
                }
                if watcher.renovate {
                    let health = &repository.renovate;
                    let issue = health.config_error.or(health.dashboard);
                    let link = match issue {
                        Some(number) => format!("{web}/{remote_path}/issues/{number}"),
                        None => format!("{web}/{remote_path}"),
                    };
                    let details = AttentionDetails {
                        label: format!("{remote_path} · Renovate"),
                        forge_url: Some(link),
                        forge_issue: issue.is_some(),
                        untrusted_title: health.problems.first().cloned().unwrap_or_default(),
                        ..AttentionDetails::default()
                    };
                    let subject = format!("renovate:{}/{}", watcher.project, watcher.repository_id);
                    if let Some(since) = health.config_error_since {
                        // A problem older than enrollment waits its grace period from then on.
                        let since = since.max(enrolled_at);
                        items.push((
                            format!("{subject}:config"),
                            watcher.project.clone(),
                            Classification {
                                kind: AttentionKind::Stuck,
                                reason: "renovate_config_error",
                                since,
                            },
                            details.clone(),
                        ));
                    }
                    if health.dashboard.is_some()
                        && let Some(last) = health.last_activity_at
                        && (now - last).as_secs() >= i64::from(stale_days) * 86_400
                    {
                        items.push((
                            format!("{subject}:run"),
                            watcher.project.clone(),
                            Classification {
                                kind: AttentionKind::Stuck,
                                reason: "renovate_stale",
                                // Stale since its threshold passed, and not before enrollment.
                                since: (last
                                    + SignedDuration::from_secs(i64::from(stale_days) * 86_400))
                                .max(enrolled_at),
                            },
                            AttentionDetails {
                                untrusted_title: String::new(),
                                ..details
                            },
                        ));
                    }
                }
            }
        }
        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artidezi_forge::Actor;

    const DAY: i64 = 86_400;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::parse_rfc3339("2026-01-01T00:00:00Z").unwrap()
            + SignedDuration::from_secs(seconds)
    }

    fn repository(enrolled: Option<i64>) -> ObservedRepository {
        ObservedRepository {
            key: "forge/org/app".into(),
            forge: "forge".into(),
            remote: "org/app".into(),
            enrolled_at: enrolled.map(at),
            next_at: at(0),
            threads_watermark: None,
            threads_listed_at: None,
            comments_watermark: None,
            last_full_at: None,
            renovate_checked_at: None,
            renovate: RenovateHealth::default(),
            unlisted_comments: Default::default(),
            people_enrolled_at: enrolled.map(at),
        }
    }

    fn listed(number: u64, author: &str, created: i64) -> ObservedThread {
        ObservedThread {
            number,
            pull_request: false,
            title: "Crash on start".into(),
            body: String::new(),
            author: Actor {
                login: author.into(),
                bot: author.ends_with("[bot]"),
            },
            open: true,
            merged: false,
            draft: false,
            created_at: at(created),
            updated_at: at(created),
            closed_at: None,
            comments: 0,
        }
    }

    fn stored(number: u64, author: &str, created: i64) -> StoredThread {
        ingest_thread(
            None,
            &listed(number, author, created),
            &repository(Some(0)),
            false,
            false,
        )
        .unwrap()
    }

    fn reply(id: u64, login: &str, seconds: i64) -> ThreadActivity {
        ThreadActivity {
            id,
            review: false,
            at: at(seconds),
            login: login.into(),
            changes_requested: false,
        }
    }

    fn bots(login: &str, marked: bool) -> bool {
        marked
            || login.eq_ignore_ascii_case("renovate")
            || login.eq_ignore_ascii_case("updater")
            || login.eq_ignore_ascii_case("artidezi")
    }

    fn classify_at(
        thread: &StoredThread,
        covered: bool,
        now: i64,
    ) -> Option<(&'static str, Timestamp)> {
        let ctx = ThreadContext {
            enrolled_at: at(0),
            is_bot: &bots,
            artidezi: "artidezi",
            covered,
            improvement: false,
            unanswered_days: 3,
            now: at(now),
        };
        classify_thread(thread, &ctx).map(|found| (found.reason, found.since))
    }

    #[test]
    fn new_threads_from_people_wait_for_someone_else_to_answer() {
        let mut issue = stored(1, "ann", 100);
        assert!(!issue.baseline && issue.history_known);
        assert_eq!(classify_at(&issue, true, 200), Some(("new_issue", at(100))));
        // The author adding details is no answer; a bot's comment is none either.
        issue.record(reply(1, "ann", 150));
        issue.record(reply(2, "renovate", 160));
        assert_eq!(classify_at(&issue, true, 200), Some(("new_issue", at(100))));
        // After three days without an answer, the same item, about the same, says so.
        assert_eq!(
            classify_at(&issue, true, 100 + 3 * DAY),
            Some(("new_issue", at(100)))
        );
        let ctx = |now| ThreadContext {
            enrolled_at: at(0),
            is_bot: &bots,
            artidezi: "artidezi",
            covered: true,
            improvement: false,
            unanswered_days: 3,
            now: at(now),
        };
        assert!(
            !classify_thread(&issue, &ctx(100 + 3 * DAY - 1))
                .unwrap()
                .waiting_for_reply
        );
        assert!(
            classify_thread(&issue, &ctx(100 + 3 * DAY))
                .unwrap()
                .waiting_for_reply
        );
        // Anyone else answering resolves it.
        issue.record(reply(3, "bob", 300));
        assert_eq!(classify_at(&issue, true, 400), None);
        // The author replying again waits quietly until it has waited three days.
        issue.record(reply(4, "ann", 500));
        assert_eq!(classify_at(&issue, true, 600), None);
        assert_eq!(
            classify_at(&issue, true, 500 + 3 * DAY),
            Some(("unanswered", at(500)))
        );
        issue.open = false;
        assert_eq!(classify_at(&issue, true, 500 + 3 * DAY), None);

        let mut pull = stored(2, "ann", 100);
        pull.pull_request = true;
        assert_eq!(
            classify_at(&pull, true, 200),
            Some(("new_pull_request", at(100)))
        );
        // A review from someone else answers a pull request.
        pull.record(ThreadActivity {
            review: true,
            ..reply(7, "bob", 150)
        });
        assert_eq!(classify_at(&pull, true, 200), None);
    }

    #[test]
    fn drafts_wait_for_nobody_until_they_are_ready() {
        let mut pull = listed(3, "ann", 100);
        pull.pull_request = true;
        pull.draft = true;
        let mut repo = repository(Some(0));
        let mut thread = ingest_thread(None, &pull, &repo, false, false).unwrap();
        assert_eq!(classify_at(&thread, true, 200), None);
        // Listed as a draft until a listing that, allowing for clock differences, showed the
        // forge's state at 900; then left draft, and the latest update came at 1,000.
        repo.threads_listed_at = Some(at(900 + CLOCK_SKEW_SECONDS));
        pull.draft = false;
        pull.updated_at = at(1_000);
        let thread = { ingest_thread(Some(&mut thread), &pull, &repo, false, false).unwrap() };
        assert_eq!(thread.ready_at, Some(at(900)));
        assert_eq!(
            classify_at(&thread, true, 1_100),
            Some(("ready_for_review", at(900)))
        );
    }

    #[test]
    fn edits_after_leaving_draft_or_reopening_do_not_hide_replies_in_between() {
        let mut repo = repository(Some(0));
        // A draft pull request and a closed issue, both last listed at 200.
        let mut pull = listed(4, "ann", 100);
        pull.pull_request = true;
        pull.draft = true;
        let mut ready = ingest_thread(None, &pull, &repo, false, false).unwrap();
        let mut issue = listed(5, "ann", 100);
        issue.open = false;
        let mut reopened = ingest_thread(None, &issue, &repo, false, false).unwrap();
        repo.threads_listed_at = Some(at(200 + CLOCK_SKEW_SECONDS));
        // Before the next listing, each changes state at 300, Bob answers at 400, and a new
        // title at 500 is the latest update listed.
        for (stored, listed) in [(&mut ready, &mut pull), (&mut reopened, &mut issue)] {
            listed.draft = false;
            listed.open = true;
            listed.title = "Crash on start with an empty configuration".into();
            listed.updated_at = at(500);
            ingest_thread(Some(&mut *stored), listed, &repo, false, false).unwrap();
            stored.record(reply(stored.number * 10, "bob", 400));
            // The change counts from the previous listing: Bob's answer is not before it.
            assert_eq!(stored.boundary(), at(200));
            assert_eq!(classify_at(stored, true, 600), None);
        }
    }

    /// A small deterministic generator, so the property test needs no extra dependency.
    struct Lcg(u64);

    impl Lcg {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % n
        }
    }

    #[test]
    fn people_answering_each_other_on_a_bot_pull_request() {
        // Ann and Bob answer each other 20 times; Ann's 21st comment waits for an answer.
        let mut bot = stored(15, "renovate", 100);
        bot.pull_request = true;
        for n in 0..21 {
            let login = if n % 2 == 0 { "ann" } else { "bob" };
            bot.record(reply(n + 1, login, 200 + n as i64));
        }
        assert_eq!(classify_at(&bot, true, 400), Some(("bot_comment", at(220))));
        bot.record(reply(30, "bob", 300));
        assert_eq!(classify_at(&bot, true, 400), None);
    }

    #[test]
    fn reviews_read_after_many_comments_count_where_they_were_submitted() {
        // Carl reviews a covered bot pull request, then Ann and Bob answer each other 201 times.
        // Passes read the comments, but the review listing has not run yet.
        let mut bot = stored(15, "renovate", 100);
        bot.pull_request = true;
        for n in 0..201 {
            let login = if n % 2 == 0 { "ann" } else { "bob" };
            bot.record(reply(n + 10, login, 200 + n as i64));
        }
        assert_eq!(bot.activity.len(), 201, "every reply is kept");
        assert_eq!(
            classify_at(&bot, true, 1_000),
            Some(("bot_comment", at(400)))
        );
        // Carl asked first, so Ann's latest comment answers Bob instead of asking.
        bot.record(ThreadActivity {
            review: true,
            ..reply(1, "carl", 150)
        });
        assert_eq!(classify_at(&bot, true, 1_000), None);
    }

    #[test]
    fn a_reopening_learned_after_many_replies_ends_every_earlier_wait() {
        // Bob answered, then Ann followed up 205 times; the issue was closed and reopened in
        // between, which a listing reports only afterwards.
        let mut issue = stored(18, "ann", 100);
        issue.record(reply(1, "bob", 150));
        for n in 0..205 {
            issue.record(reply(10 + n, "ann", 200 + n as i64));
        }
        assert_eq!(
            classify_at(&issue, true, 200 + 3 * DAY),
            Some(("unanswered", at(200)))
        );
        issue.reopened_at = Some(at(300));
        // The wait starts at the reopening: the follow-ups before it are over.
        assert_eq!(
            classify_at(&issue, true, 200 + 3 * DAY),
            Some(("reopened", at(300)))
        );
    }

    #[test]
    fn conversations_too_long_to_keep_give_no_item() {
        let mut issue = stored(19, "ann", 100);
        for n in 0..StoredThread::REPLY_LIMIT as u64 {
            issue.record(reply(n, "ann", 200 + n as i64));
        }
        assert!(!issue.replies_overflow);
        assert!(classify_at(&issue, true, 200 + 3 * DAY).is_some());
        issue.record(reply(10_000, "ann", 10_000));
        assert!(issue.replies_overflow && issue.activity.is_empty());
        assert_eq!(classify_at(&issue, true, 200 + 3 * DAY), None);
        // Nothing more is recorded: an answer would not be complete evidence either.
        issue.record(reply(10_001, "bob", 10_001));
        assert!(issue.activity.is_empty());
        assert_eq!(classify_at(&issue, true, 20_000), None);
    }

    #[test]
    fn dismissed_or_deleted_reviews_no_longer_count() {
        let mut bot = stored(20, "renovate", 100);
        bot.pull_request = true;
        let changes = ThreadActivity {
            review: true,
            changes_requested: true,
            ..reply(1, "ann", 150)
        };
        bot.replace_reviews([changes.clone()]);
        bot.record(reply(1, "ann", 160));
        assert_eq!(
            classify_at(&bot, true, 400),
            Some(("changes_requested", at(150)))
        );
        // The next listing no longer reports the review: only the comment asks.
        bot.replace_reviews([]);
        assert_eq!(classify_at(&bot, true, 400), Some(("bot_comment", at(160))));
        assert_eq!(bot.activity, vec![reply(1, "ann", 160)]);
        // A whole read of the conversation drops a deleted comment, and keeps reviews.
        bot.replace_reviews([changes.clone()]);
        bot.replace_comments([]);
        assert_eq!(bot.activity, vec![changes]);
    }

    #[test]
    fn a_change_request_asks_even_right_after_an_answer() {
        let mut bot = stored(16, "renovate", 100);
        bot.pull_request = true;
        bot.record(reply(1, "ann", 150));
        bot.record(reply(2, "bob", 160));
        assert_eq!(classify_at(&bot, true, 400), None);
        let changes = |id, login, seconds| ThreadActivity {
            review: true,
            changes_requested: true,
            ..reply(id, login, seconds)
        };
        // Bob answered, then requested changes: that asks, from the request.
        bot.record(changes(3, "bob", 170));
        assert_eq!(
            classify_at(&bot, true, 400),
            Some(("changes_requested", at(170)))
        );
        // Bob's follow-ups keep it, however many.
        for n in 0..250 {
            bot.record(reply(10 + n, "bob", 180 + n as i64 / 10));
        }
        assert_eq!(
            classify_at(&bot, true, 400),
            Some(("changes_requested", at(170)))
        );
        // Someone else answering resolves it; their own change request asks again.
        bot.record(reply(400, "ann", 300));
        assert_eq!(classify_at(&bot, true, 400), None);
        bot.record(reply(401, "carl", 310));
        bot.record(changes(402, "ann", 320));
        assert_eq!(
            classify_at(&bot, true, 400),
            Some(("changes_requested", at(320)))
        );
    }

    #[test]
    fn bot_drafts_wait_for_nobody_until_they_are_ready() {
        let mut bot = stored(17, "renovate", 100);
        bot.pull_request = true;
        bot.draft = true;
        bot.record(reply(1, "ann", 150));
        assert_eq!(classify_at(&bot, true, 400), None);
        assert_eq!(classify_at(&bot, false, 400), None);
        // Ready for review: what was said on the draft is over.
        bot.draft = false;
        bot.ready_at = Some(at(1_000));
        assert_eq!(classify_at(&bot, true, 1_100), None);
        assert_eq!(
            classify_at(&bot, false, 1_100),
            Some(("uncovered_bot", at(1_000)))
        );
        bot.record(reply(2, "ann", 1_050));
        assert_eq!(
            classify_at(&bot, true, 1_100),
            Some(("bot_comment", at(1_050)))
        );
    }

    #[test]
    fn replies_read_in_any_order_classify_like_the_whole_history() {
        let logins = ["ann", "bob", "Bob", "carl"];
        let mut rng = Lcg(7);
        let mut long = 0;
        for case in 0..1_200 {
            let bot = case % 2 == 1;
            let pull = bot || rng.below(2) == 0;
            let mut replies: Vec<ThreadActivity> = Vec::new();
            let mut seconds = 100;
            // Some conversations are mostly reviews, some mostly comments.
            let review_share = 1 + rng.below(3);
            // A change request asks whatever came before, so some have none, to depend on all.
            let changes_one_in = [0, 3, 12][rng.below(3) as usize];
            // Most are short; some are longer than any earlier bound on kept replies.
            let count = if rng.below(4) == 0 {
                rng.below(260)
            } else {
                rng.below(40)
            };
            for id in 1..=count {
                seconds += 1 + rng.below(3) as i64;
                // Runs of one account are common: half the time the same one replies again.
                let login = match replies.last() {
                    Some(last) if rng.below(2) == 0 => last.login.clone(),
                    _ => logins[rng.below(logins.len() as u64) as usize].to_owned(),
                };
                let review = pull && rng.below(4) < review_share;
                replies.push(ThreadActivity {
                    id,
                    review,
                    at: at(seconds),
                    login,
                    changes_requested: review
                        && changes_one_in > 0
                        && rng.below(changes_one_in) == 0,
                });
            }
            long += usize::from(replies.len() > 200);
            let author = if bot { "renovate" } else { "ann" };
            let mut base = stored(1, author, 100);
            base.pull_request = pull;
            // Some reviews are dismissed before the last review listing, which then leaves them
            // out; earlier listings reported them.
            let dismissed: BTreeSet<u64> = replies
                .iter()
                .filter(|reply| reply.review && rng.below(8) == 0)
                .map(|reply| reply.id)
                .collect();
            // Sometimes reopened at some point of the conversation: what came before is over.
            // A listing reports it at some pass, before or after the replies around it.
            let reopened =
                (rng.below(3) == 0).then(|| at(100 + rng.below((seconds - 99) as u64) as i64));
            let mut whole = base.clone();
            whole.reopened_at = reopened;
            whole.activity = replies
                .iter()
                .filter(|reply| !(reply.review && dismissed.contains(&reply.id)))
                .cloned()
                .collect();
            // The comment and the review streams are each read up to a point at a time, in any
            // order relative to each other, newest first, and with earlier ones read again.
            let mut kept = base.clone();
            let (comments, reviews): (Vec<_>, Vec<_>) =
                replies.iter().cloned().partition(|reply| !reply.review);
            let mut comments_to = 100;
            let mut reviews_to = if pull { 100 } else { seconds };
            // One stream may run far ahead of the other, or even be read completely first.
            let comments_ahead = rng.below(4);
            let reopen_learned = 100 + rng.below((seconds - 99) as u64) as i64;
            while comments_to < seconds || reviews_to < seconds {
                let to = |from: i64, rng: &mut Lcg| (from + 1 + rng.below(30) as i64).min(seconds);
                if reviews_to == seconds || (comments_to < seconds && rng.below(4) < comments_ahead)
                {
                    let next = to(comments_to, &mut rng);
                    let mut batch: Vec<ThreadActivity> = comments
                        .iter()
                        .filter(|c| c.at > at(comments_to) && c.at <= at(next))
                        .rev()
                        .cloned()
                        .collect();
                    let again = rng.below(comments.len() as u64 + 1) as usize;
                    batch.extend(
                        comments
                            .iter()
                            .filter(|c| c.at <= at(comments_to))
                            .take(again)
                            .cloned(),
                    );
                    kept.record_all(batch);
                    comments_to = next;
                } else {
                    // A review listing reports every review not dismissed by then.
                    reviews_to = to(reviews_to, &mut rng);
                    let last = reviews_to == seconds;
                    kept.replace_reviews(
                        reviews
                            .iter()
                            .filter(|r| r.at <= at(reviews_to))
                            .filter(|r| !(last && dismissed.contains(&r.id)))
                            .cloned(),
                    );
                }
                if comments_to.max(reviews_to) >= reopen_learned {
                    kept.reopened_at = reopened;
                }
            }
            kept.reopened_at = reopened;
            assert_eq!(kept.activity, whole.activity, "case {case}");
            for now in [seconds + 10, seconds + 4 * DAY] {
                for covered in [true, false] {
                    assert_eq!(
                        classify_at(&kept, covered, now),
                        classify_at(&whole, covered, now),
                        "case {case}: {replies:?}"
                    );
                }
            }
        }
        assert!(long > 50, "only {long} cases had more than 200 replies");
    }

    #[test]
    fn many_follow_ups_keep_what_they_follow() {
        // Someone answered, then the author followed up more often than replies are kept.
        let mut issue = stored(13, "ann", 100);
        issue.record(reply(1, "bob", 200));
        for n in 0..210 {
            issue.record(reply(10 + n, "ann", 300 + n as i64));
        }
        assert_eq!(classify_at(&issue, true, 400), None);
        assert_eq!(
            classify_at(&issue, true, 300 + 3 * DAY),
            Some(("unanswered", at(300)))
        );

        // A person's request on a bot's pull request waits from its first comment, and a change
        // request among many comments still leads.
        let mut bot = stored(14, "renovate", 100);
        bot.pull_request = true;
        bot.record(ThreadActivity {
            review: true,
            changes_requested: true,
            ..reply(1, "ann", 150)
        });
        for n in 0..250 {
            bot.record(reply(10 + n, "ann", 200 + n as i64));
        }
        assert_eq!(
            classify_at(&bot, true, 400),
            Some(("changes_requested", at(150)))
        );
    }

    #[test]
    fn a_reopening_or_readiness_ends_every_earlier_wait() {
        // An unanswered comment from before the issue was closed does not hide its reopening.
        let mut issue = stored(11, "ann", 100);
        issue.record(reply(1, "ann", 150));
        issue.reopened_at = Some(at(1_000));
        assert_eq!(
            classify_at(&issue, true, 1_100),
            Some(("reopened", at(1_000)))
        );
        // Answered after the reopening: nothing; the author asking again waits from then.
        issue.record(reply(2, "bob", 1_050));
        assert_eq!(classify_at(&issue, true, 1_100), None);
        issue.record(reply(3, "ann", 1_200));
        assert_eq!(
            classify_at(&issue, true, 1_200 + 3 * DAY),
            Some(("unanswered", at(1_200)))
        );

        // Ready for review, then closed and reopened: the reopening is the wait, not the
        // readiness before it, nor the other way round.
        let mut pull = stored(12, "ann", 100);
        pull.pull_request = true;
        pull.ready_at = Some(at(200));
        pull.reopened_at = Some(at(1_000));
        assert_eq!(
            classify_at(&pull, true, 1_100),
            Some(("reopened", at(1_000)))
        );
        pull.ready_at = Some(at(2_000));
        assert_eq!(
            classify_at(&pull, true, 2_100),
            Some(("ready_for_review", at(2_000)))
        );
    }

    #[test]
    fn enrollment_silences_the_past_but_keeps_what_is_still_unanswered() {
        let repo = repository(None);
        let mut old = listed(4, "ann", -30 * DAY);
        old.comments = 2;
        let mut thread = ingest_thread(None, &old, &repo, true, false).unwrap();
        assert!(thread.baseline && !thread.history_known);
        // Until its earlier replies are read, it cannot be told apart from an answered one.
        assert_eq!(classify_at(&thread, true, 100), None);
        thread.history_known = true;
        thread.record(reply(1, "ann", -29 * DAY));
        // Unanswered at enrollment: backlog, waiting from enrollment.
        assert_eq!(classify_at(&thread, true, 100), Some(("backlog", at(0))));
        // Answered before enrollment: nothing.
        thread.record(reply(2, "bob", -28 * DAY));
        assert_eq!(classify_at(&thread, true, 100), None);

        // A bot's pull request open at enrollment: a person's request still unanswered then
        // waits from enrollment, once its comments and reviews are read.
        let mut bot = listed(5, "renovate", -DAY);
        bot.pull_request = true;
        bot.comments = 1;
        let mut pull = ingest_thread(None, &bot, &repo, true, false).unwrap();
        assert!(!pull.history_known, "a person may have asked something");
        pull.record(reply(3, "ann", -10));
        assert_eq!(classify_at(&pull, true, 100), None);
        pull.history_known = true;
        assert_eq!(classify_at(&pull, true, 100), None, "reviews unknown");
        pull.reviews_read_at = Some(pull.updated_at);
        assert_eq!(classify_at(&pull, true, 100), Some(("bot_comment", at(0))));
        // Answered before enrollment: silent; asked again later: from then.
        pull.record(reply(4, "bob", -5));
        assert_eq!(classify_at(&pull, true, 100), None);
        pull.record(reply(5, "ann", 50));
        assert_eq!(classify_at(&pull, true, 100), Some(("bot_comment", at(50))));
        // Uncovered at enrollment: listed from enrollment, not from its creation.
        bot.comments = 0;
        let mut quiet = ingest_thread(None, &bot, &repo, true, false).unwrap();
        assert!(quiet.history_known);
        quiet.reviews_read_at = Some(quiet.updated_at);
        assert_eq!(
            classify_at(&quiet, false, 100),
            Some(("uncovered_bot", at(0)))
        );
        // A bot's issue needs no history read.
        let mut dashboard = listed(6, "renovate[bot]", -DAY);
        dashboard.comments = 3;
        assert!(
            ingest_thread(None, &dashboard, &repo, true, false)
                .unwrap()
                .history_known
        );
    }

    #[test]
    fn listings_after_enrollment_tell_new_threads_from_reopened_ones() {
        let repo = repository(Some(10 * DAY));
        let new =
            ingest_thread(None, &listed(6, "ann", 10 * DAY + 5), &repo, false, false).unwrap();
        assert!(!new.baseline && new.reopened_at.is_none());
        // Older than enrollment, open, and unknown: it was closed then and reopened since.
        let mut old = listed(7, "ann", DAY);
        old.updated_at = at(11 * DAY);
        let reopened = ingest_thread(None, &old, &repo, false, false).unwrap();
        assert!(reopened.baseline && reopened.history_known);
        assert_eq!(reopened.reopened_at, Some(at(11 * DAY)));
        let ctx = ThreadContext {
            enrolled_at: at(10 * DAY),
            is_bot: &bots,
            artidezi: "artidezi",
            covered: true,
            improvement: false,
            unanswered_days: 3,
            now: at(11 * DAY + 10),
        };
        assert_eq!(
            classify_thread(&reopened, &ctx).map(|found| found.reason),
            Some("reopened")
        );

        // A known closed thread opening again is reopened too; closing records nothing else.
        let mut known = new.clone();
        let mut closed = listed(6, "ann", 10 * DAY + 5);
        closed.open = false;
        closed.updated_at = at(10 * DAY + 50);
        ingest_thread(Some(&mut known), &closed, &repo, false, false).unwrap();
        assert!(!known.open && known.reopened_at.is_none());
        closed.open = true;
        closed.updated_at = at(10 * DAY + 90);
        let again = ingest_thread(Some(&mut known), &closed, &repo, false, false).unwrap();
        // No earlier than the update that the listing showing it closed reported.
        assert_eq!(again.reopened_at, Some(at(10 * DAY + 50)));
        // Listing it again unchanged changes nothing.
        assert!(ingest_thread(Some(&mut known), &closed, &repo, false, false).is_none());
    }

    #[test]
    fn fewer_comments_than_before_have_the_conversation_read_again() {
        let repo = repository(Some(0));
        let mut listing = listed(6, "ann", 5);
        listing.comments = 2;
        let mut thread = ingest_thread(None, &listing, &repo, false, false).unwrap();
        assert!(thread.history_known && !thread.history_due);
        // New comments arrive through the comment listing.
        listing.comments = 3;
        let more = ingest_thread(Some(&mut thread), &listing, &repo, false, false).unwrap();
        assert!(!more.history_due);
        // A deleted one is listed nowhere: the conversation is read again.
        listing.comments = 2;
        let fewer = ingest_thread(Some(&mut thread), &listing, &repo, false, false).unwrap();
        assert!(fewer.history_due && fewer.history_known);
    }

    #[test]
    fn backlog_waits_for_a_reply_from_enrollment() {
        let repo = repository(None);
        let thread = ingest_thread(None, &listed(4, "ann", -30 * DAY), &repo, true, false).unwrap();
        let classify = |now: i64| {
            let ctx = ThreadContext {
                enrolled_at: at(0),
                is_bot: &bots,
                artidezi: "artidezi",
                covered: true,
                improvement: false,
                unanswered_days: 3,
                now: at(now),
            };
            classify_thread(&thread, &ctx).unwrap()
        };
        // Shown as waiting once it has lasted from enrollment; what it is about stays.
        let early = classify(3 * DAY - 1);
        assert_eq!(
            (early.reason, early.since, early.waiting_for_reply),
            ("backlog", at(0), false)
        );
        let late = classify(3 * DAY);
        assert_eq!(
            (late.reason, late.since, late.waiting_for_reply),
            ("backlog", at(0), true)
        );
    }

    #[test]
    fn bot_pull_requests_need_people_only_when_uncovered_or_spoken_to() {
        let mut bot = stored(8, "renovate", 100);
        bot.pull_request = true;
        assert_eq!(classify_at(&bot, true, 200), None);
        assert_eq!(
            classify_at(&bot, false, 200),
            Some(("uncovered_bot", at(100)))
        );
        // ArtiDezi's own proposals have items of their own; bot issues (dashboards) have none.
        let mut own = stored(9, "artidezi", 100);
        own.pull_request = true;
        assert_eq!(classify_at(&own, false, 200), None);
        let dashboard = stored(10, "renovate", 100);
        assert_eq!(classify_at(&dashboard, false, 200), None);

        // A change request leads, and the comment stays until someone else answers.
        bot.record(reply(1, "ann", 150));
        assert_eq!(classify_at(&bot, true, 200), Some(("bot_comment", at(150))));
        bot.record(ThreadActivity {
            review: true,
            changes_requested: true,
            ..reply(2, "ann", 160)
        });
        assert_eq!(
            classify_at(&bot, true, 200),
            Some(("changes_requested", at(150)))
        );
        bot.record(reply(3, "bob", 170));
        assert_eq!(classify_at(&bot, true, 200), None);
        assert_eq!(
            classify_at(&bot, false, 200),
            Some(("uncovered_bot", at(100)))
        );
    }

    #[test]
    fn improvement_issues_need_people_only_when_spoken_to() {
        let classify = |thread: &StoredThread, improvement: bool| {
            let ctx = ThreadContext {
                enrolled_at: at(0),
                is_bot: &bots,
                artidezi: "artidezi",
                covered: false,
                improvement,
                unanswered_days: 3,
                now: at(300),
            };
            classify_thread(thread, &ctx).map(|found| (found.reason, found.since))
        };
        let mut issue = stored(12, "artidezi", 100);
        // Never uncovered, and no item of its own: its fix has those.
        assert_eq!(classify(&issue, true), None);
        issue.record(reply(1, "ann", 150));
        assert_eq!(
            classify(&issue, false),
            None,
            "other issues of ArtiDezi stay silent"
        );
        assert_eq!(classify(&issue, true), Some(("bot_comment", at(150))));
        // ArtiDezi's own comment does not answer; someone else's does.
        issue.record(reply(2, "artidezi", 160));
        assert_eq!(classify(&issue, true), Some(("bot_comment", at(150))));
        issue.record(reply(3, "bob", 170));
        assert_eq!(classify(&issue, true), None);
        issue.record(reply(4, "ann", 180));
        issue.open = false;
        assert_eq!(classify(&issue, true), None);

        // Listed with comments at enrollment, its history is read like a bot's pull request's,
        // even when the forge marks its author as a bot.
        let mut listed = listed(13, "artidezi[bot]", 100);
        listed.comments = 2;
        let read = |improvement| {
            ingest_thread(None, &listed, &repository(Some(0)), true, improvement)
                .unwrap()
                .history_known
        };
        assert!(read(false), "a bot's issue needs no history");
        assert!(!read(true));
    }

    #[test]
    fn humans_and_bots_are_told_apart_by_forge_marks_and_configuration() {
        let config: Forge = serde_json::from_value(serde_json::json!({
            "provider": "forgejo",
            "api_base_url": "https://code.example.org",
            "credential_ref": "token",
            "bot_login": "artidezi",
            "automation_logins": ["renovate"]
        }))
        .unwrap();
        assert!(automation(Some(&config), "Renovate", false));
        assert!(automation(Some(&config), "artidezi", false));
        assert!(automation(Some(&config), "forgejo-actions", true));
        assert!(!automation(Some(&config), "ann", false));
        assert!(!automation(None, "renovate", false));
    }

    const DASHBOARD: &str = "This issue lists Renovate updates.\n\n## Repository Problems\n\nRenovate tried to run on this repository, but found these problems.\n\n - ⚠️ WARN: Found renovate config warnings\n - ❌ ERROR: Invalid configuration option: packageRules[0].foo (config)\n - ❌ ERROR: Error updating branch: update failure\n\n## Open\n\n - [ ] <!-- rebase-branch=renovate/foo -->Update foo\n - ❌ ERROR: config not in this section\n";

    #[test]
    fn dashboard_problems_are_configuration_errors_of_their_own_section() {
        assert_eq!(
            dashboard_problems(DASHBOARD),
            vec!["ERROR: Invalid configuration option: packageRules[0].foo (config)".to_owned()]
        );
        assert!(dashboard_problems("## Open\n - ❌ ERROR: config").is_empty());
    }

    #[test]
    fn renovate_health_comes_from_its_own_issues_and_pull_requests() {
        let is_bot = |thread: &StoredThread| bots(&thread.author, thread.author_bot);
        let mut dashboard = stored(20, "renovate", 0);
        dashboard.title = DASHBOARD_TITLE.into();
        dashboard.updated_at = at(10 * DAY);
        let mut update = stored(21, "renovate", 0);
        update.pull_request = true;
        update.updated_at = at(20 * DAY);
        let health = renovate_health(
            &[dashboard.clone(), update.clone()],
            &is_bot,
            &RenovateHealth::default(),
            at(40 * DAY),
        )
        .unwrap();
        assert_eq!(health.dashboard, Some(20));
        assert_eq!(
            health.last_activity_at,
            Some(at(20 * DAY)),
            "its pull requests count"
        );
        assert_eq!(health.config_error_since, None);

        // A dashboard from a person is no evidence; nothing found is unknown, not healthy.
        let mut forged = dashboard.clone();
        forged.author = "mallory".into();
        assert_eq!(
            renovate_health(&[forged], &is_bot, &RenovateHealth::default(), at(0)),
            None
        );

        // A configuration issue or an ERROR about configuration on the dashboard.
        let mut action = stored(22, "renovate", 5 * DAY);
        action.title = RENOVATE_ACTION_TITLES[0].into();
        let health =
            renovate_health(&[action], &is_bot, &RenovateHealth::default(), at(6 * DAY)).unwrap();
        assert_eq!(
            (health.config_error, health.config_error_since),
            (Some(22), Some(at(5 * DAY)))
        );
        dashboard.body = Some(DASHBOARD.into());
        let health = renovate_health(
            &[dashboard],
            &is_bot,
            &RenovateHealth {
                config_error_since: Some(at(7 * DAY)),
                ..Default::default()
            },
            at(8 * DAY),
        )
        .unwrap();
        assert_eq!(health.problems.len(), 1);
        assert_eq!(
            health.config_error_since,
            Some(at(7 * DAY)),
            "keeps its start"
        );
    }

    #[test]
    fn renovate_activity_outlives_forgotten_pull_requests() {
        let is_bot = |thread: &StoredThread| bots(&thread.author, thread.author_bot);
        let mut dashboard = stored(20, "renovate", 0);
        dashboard.title = DASHBOARD_TITLE.into();
        dashboard.updated_at = at(DAY);
        let mut update = stored(21, "renovate", 0);
        update.pull_request = true;
        update.open = false;
        update.updated_at = at(29 * DAY);
        let seen = renovate_health(
            &[dashboard.clone(), update],
            &is_bot,
            &RenovateHealth::default(),
            at(30 * DAY),
        )
        .unwrap();
        assert_eq!(seen.last_activity_at, Some(at(29 * DAY)));
        // The closed pull request is forgotten later: what was seen of Renovate stays.
        let later = renovate_health(&[dashboard.clone()], &is_bot, &seen, at(60 * DAY)).unwrap();
        assert_eq!(later.last_activity_at, Some(at(29 * DAY)));
        // Activity of another account says nothing about this one.
        let mut other = dashboard;
        other.author = "updater".into();
        let other = renovate_health(&[other], &is_bot, &seen, at(60 * DAY)).unwrap();
        assert_eq!(other.last_activity_at, Some(at(DAY)));
    }

    #[test]
    fn repositories_are_watched_once_per_forge_and_remote() {
        let yaml = r#"
schema_version: 1
instance: {name: test, bot_identity: {name: Bot, email: bot@example.invalid}, data_dir: /tmp/x, admin_token_ref: admin}
model_endpoints: {}
worker_pools: {}
agent_profiles: {}
forges:
  forge: {provider: fake, api_base_url: http://fake.invalid, credential_ref: none, bot_login: artidezi}
projects: {}
"#;
        let config: Config = artidezi_config::parse(yaml).unwrap();
        assert!(watched_repositories(&config).is_empty());
        assert_eq!(repository_key("forge", "Org/App"), "forge/org/app");
        assert!(stagger("forge/org/app", 600).as_secs() < 600);
    }
}
