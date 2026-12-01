// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
// SPDX-License-Identifier: Apache-2.0

//! What a user can stop watching: for each repository of the projects they can read, whether
//! ArtiDezi observes what watching it would show, whether that observation is fresh, and whether
//! the user's digests deliver it. Computed from configuration and stored state only, with no forge
//! request. Anything unknown fails closed: it is never "Safe to unwatch".

use std::collections::BTreeMap;

use artidezi_config::Config;
use artidezi_config::model::{PullRequestAction, PullRequestMode};
use artidezi_contract::time::Timestamp;
use artidezi_store::model::{
    AttentionKind, AttentionSubscription, DigestBatch, DigestCadence, DigestDestination,
    DigestState, ObservationSignal, ObservedRepository, SignalStatus, StoredThread,
    SubscriptionScope, TrackedPullRequest, attention_age,
};

use crate::digests::DestinationStatus;
use crate::observation::{
    SIGNAL_COMMENTS, SIGNAL_RENOVATE, SIGNAL_REVIEWS, SIGNAL_TARGETS, SIGNAL_THREADS,
    repository_key,
};

/// Observation older than this many intervals counts as behind, with a floor of
/// [`STALE_FLOOR_SECONDS`]: passes are staggered and a few repositories are read per tick.
const STALE_INTERVALS: i64 = 3;
const STALE_FLOOR_SECONDS: i64 = 1_800;

/// What a row's verdict is, from best to worst: the worst reason decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verdict {
    /// Every kind is observed, fresh and delivered by a working digest.
    Safe,
    /// A digest misses this project or a kind: the user can add it.
    Digest,
    /// The digests that would cover it are paused or cannot be sent.
    Delivery,
    /// Observation is stale, failing, unsupported, catching up or not started.
    Behind,
    /// Configuration leaves out what watching would show.
    NotObserved,
    /// The user's digests deliberately leave the project out.
    Choice,
}

/// Where a reason can be fixed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fix {
    /// Nothing the user can change here; waiting or the operator helps.
    None,
    /// The project's configuration, shown on the Projects page; the operator changes it.
    Project,
    /// The Workers page, where automatic work is paused and resumed.
    Workers,
    /// The repository's changes on Incoming changes, where an assessment is evaluated again.
    IncomingChanges,
    /// Renovate's own documentation of its Dependency Dashboard.
    RenovateDashboard,
    /// The Notifications section of the Account page.
    Notifications,
    /// The edit form of one of the user's subscriptions.
    Subscription(String),
    /// The form for a new subscription.
    NewSubscription,
}

/// Why a row is not safe to unwatch. Texts are trusted: built from configuration, identifiers,
/// counts and adapter details.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reason {
    pub verdict: Verdict,
    /// The verdict's wording when this reason decides it, such as `Add “From people” to a digest`.
    pub headline: String,
    pub text: String,
    pub fix: Fix,
}

/// How one column of a row looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckState {
    /// Observed and fresh.
    Covered,
    /// Nothing to show, and not a gap by itself.
    Neutral,
    /// Configuration leaves it out.
    Gap,
    /// Observation is behind.
    Behind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub state: CheckState,
    /// A short status, such as `Observed`, `Catching up` or `Dry run`.
    pub label: String,
    /// A short trusted explanation, such as when it was last read.
    pub detail: Option<String>,
}

impl Check {
    fn new(state: CheckState, label: &str, detail: Option<String>) -> Self {
        Self {
            state,
            label: label.to_owned(),
            detail,
        }
    }
}

/// Whether one of the user's subscriptions that covers the project would deliver now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DigestHealth {
    Working,
    Paused,
    /// Its latest digest failed or is being retried.
    Failing,
    /// Its destination is not configured, or the account has no address or topic for it.
    Unsendable,
    /// Recorded by a newer controller: unknown schedule or scope.
    Unknown,
}

/// A subscription whose scope includes the row's project, with the kinds it includes that the
/// row needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DigestUse {
    pub id: String,
    pub name: String,
    pub destination: DigestDestination,
    pub kinds: Vec<AttentionKind>,
    pub health: DigestHealth,
}

/// One repository of one project the user can read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepositoryCoverage {
    pub project: String,
    pub repository_id: String,
    pub forge: String,
    pub remote: String,
    /// Decisions and stuck work: whether ArtiDezi assesses the repository's pull requests.
    pub assessment: Check,
    pub people: Check,
    pub renovate: Check,
    pub digests: Vec<DigestUse>,
    /// Kinds the row needs that no working digest covering the project includes.
    pub missing: Vec<AttentionKind>,
    pub verdict: Verdict,
    pub headline: String,
    /// Every reason, worst first; empty when safe.
    pub reasons: Vec<Reason>,
}

/// What the preview is computed from: configuration and stored state, read by the caller.
pub struct CoverageInput<'a> {
    pub config: &'a Config,
    /// Projects the user can read now.
    pub projects: &'a [String],
    pub repositories: &'a [ObservedRepository],
    pub signals: &'a [ObservationSignal],
    /// Open threads that dropped their replies and give no item, by repository key.
    pub overflowing: &'a BTreeMap<String, u64>,
    /// The user's subscriptions.
    pub subscriptions: &'a [AttentionSubscription],
    /// The latest digest of each of the user's subscriptions.
    pub digests: &'a [DigestBatch],
    /// Which of the user's destinations digests can be sent to.
    pub destinations: DestinationStatus,
    /// Open sources whose latest task is a dry-run assessment awaiting review or done.
    pub dry_runs: &'a [TrackedPullRequest],
    /// Automatic work is paused on the instance: discovery assesses nothing new meanwhile.
    pub discovery_paused: bool,
    pub now: Timestamp,
}

/// The display name of a kind, as on the Attention page and the subscription form.
pub fn kind_label(kind: AttentionKind) -> &'static str {
    match kind {
        AttentionKind::Decision => "Needs a decision",
        AttentionKind::People => "From people",
        AttentionKind::Stuck => "Stuck",
        AttentionKind::System => "System",
        AttentionKind::Unknown => "Unknown",
    }
}

/// The kinds a repository row needs: decisions and stuck work always (manual tasks, assessments,
/// Renovate problems), activity from people when its project observes them. System items are
/// instance-wide and never decide a row.
fn required_kinds(people: bool) -> Vec<AttentionKind> {
    let mut kinds = vec![AttentionKind::Decision];
    if people {
        kinds.push(AttentionKind::People);
    }
    kinds.push(AttentionKind::Stuck);
    kinds
}

fn quoted_kinds(kinds: &[AttentionKind]) -> String {
    let quoted: Vec<String> = kinds
        .iter()
        .map(|kind| format!("“{}”", kind_label(*kind)))
        .collect();
    match quoted.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// How long observation may go unread before it is behind.
fn stale_after(interval_seconds: u32) -> i64 {
    (STALE_INTERVALS * i64::from(interval_seconds)).max(STALE_FLOOR_SECONDS)
}

/// How sentences name what a signal reads: subject, whether it is plural, and the verb.
fn phrases(signal: &str) -> (&'static str, bool, &'static str) {
    match signal {
        SIGNAL_THREADS => ("Issues and pull requests", true, "read"),
        SIGNAL_COMMENTS => ("Comments", true, "read"),
        SIGNAL_REVIEWS => ("Reviews", true, "read"),
        SIGNAL_TARGETS => ("Bot pull requests’ target branches", true, "read"),
        _ => ("Renovate health", false, "checked"),
    }
}

fn last_read(signal: &ObservationSignal, verb: &str, now: Timestamp) -> String {
    signal.last_success_at.map_or_else(
        || format!("never {verb} successfully"),
        |at| format!("last {verb} {} ago", attention_age(at, now)),
    )
}

fn with_detail(text: String, detail: Option<&str>) -> String {
    match detail.map(str::trim).filter(|detail| !detail.is_empty()) {
        Some(detail) => format!("{text}: {detail}."),
        None => format!("{text}."),
    }
}

const BEHIND: &str = "Keep watching: observation is behind";

/// One signal's freshness, or why it is behind. `None` is fresh.
fn signal_problem(
    signal: Option<&ObservationSignal>,
    name: &str,
    max_age: i64,
    now: Timestamp,
) -> Option<(Check, Reason)> {
    let (noun, plural, verb) = phrases(name);
    let (have, were) = if plural {
        ("have", "were")
    } else {
        ("has", "was")
    };
    let behind = |label: &str, detail: Option<String>, text: String| {
        Some((
            Check::new(CheckState::Behind, label, detail),
            Reason {
                verdict: Verdict::Behind,
                headline: BEHIND.into(),
                text,
                fix: Fix::None,
            },
        ))
    };
    let not_yet = || {
        behind(
            "Not read yet",
            None,
            format!("{noun} {have} not been {verb} yet."),
        )
    };
    let Some(signal) = signal else {
        return not_yet();
    };
    let read = last_read(signal, verb, now);
    match signal.status {
        SignalStatus::Current => {
            let fresh = signal
                .last_success_at
                .is_some_and(|at| (now - at).as_secs() <= max_age);
            if fresh {
                None
            } else {
                behind(
                    "Stale",
                    Some(capitalized(&read)),
                    format!("{noun} {were} {read}."),
                )
            }
        }
        SignalStatus::CatchingUp => behind(
            "Catching up",
            signal.detail.clone(),
            with_detail(
                format!("{noun}: still reading what was open when observation began"),
                signal.detail.as_deref(),
            ),
        ),
        SignalStatus::Unsupported => behind(
            "Unsupported",
            signal.detail.clone(),
            with_detail(
                format!("{noun} cannot be {verb} with this forge’s credentials"),
                signal.detail.as_deref(),
            ),
        ),
        SignalStatus::Failing => behind(
            "Failing",
            Some(capitalized(&read)),
            with_detail(
                format!("{noun} cannot be {verb}, {read}"),
                signal.detail.as_deref(),
            ),
        ),
        // `Unknown` is Renovate's "no dashboard", which the caller handles; the others mean that
        // nothing reads it now.
        SignalStatus::Unknown | SignalStatus::NotObserved | SignalStatus::Other => not_yet(),
    }
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn covered(label: &str, signal: Option<&ObservationSignal>, now: Timestamp) -> Check {
    Check::new(
        CheckState::Covered,
        label,
        signal
            .and_then(|signal| signal.last_success_at)
            .map(|at| format!("Read {} ago", attention_age(at, now))),
    )
}

/// The health of a subscription for delivery now.
fn health(
    subscription: &AttentionSubscription,
    digests: &[DigestBatch],
    destinations: &DestinationStatus,
) -> DigestHealth {
    if subscription.cadence == DigestCadence::Unknown
        || subscription.scope == SubscriptionScope::Unknown
        || subscription.destination == DigestDestination::Unknown
    {
        return DigestHealth::Unknown;
    }
    if !subscription.enabled {
        return DigestHealth::Paused;
    }
    if destinations.unavailable(subscription.destination).is_some() {
        return DigestHealth::Unsendable;
    }
    // A failure stays recorded on the subscription until a message is accepted, also once its
    // batch is forgotten.
    if subscription.last_error.is_some() {
        return DigestHealth::Failing;
    }
    let latest = digests
        .iter()
        .find(|batch| batch.subscription_id == subscription.id);
    match latest.map(|batch| (batch.state, batch.attempts)) {
        Some((DigestState::Failed | DigestState::Unknown, _)) => DigestHealth::Failing,
        Some((DigestState::Pending, attempts)) if attempts > 0 => DigestHealth::Failing,
        _ => DigestHealth::Working,
    }
}

/// Whether a subscription's scope includes a project. An unknown scope includes nothing.
fn includes(subscription: &AttentionSubscription, project: &str) -> bool {
    subscription.covers(Some(project))
}

/// The user's digests for one project: who covers what, and why kinds are missing.
fn digest_reasons(
    input: &CoverageInput<'_>,
    project: &str,
    required: &[AttentionKind],
) -> (Vec<DigestUse>, Vec<AttentionKind>, Vec<Reason>) {
    let uses: Vec<DigestUse> = input
        .subscriptions
        .iter()
        .filter(|subscription| includes(subscription, project))
        .map(|subscription| DigestUse {
            id: subscription.id.clone(),
            name: subscription.name.clone(),
            destination: subscription.destination,
            kinds: required
                .iter()
                .copied()
                .filter(|kind| subscription.kinds.contains(kind))
                .collect(),
            health: health(subscription, input.digests, &input.destinations),
        })
        .collect();
    let working: Vec<&DigestUse> = uses
        .iter()
        .filter(|digest| digest.health == DigestHealth::Working)
        .collect();
    let missing: Vec<AttentionKind> = required
        .iter()
        .copied()
        .filter(|kind| !working.iter().any(|digest| digest.kinds.contains(kind)))
        .collect();
    let mut reasons = Vec::new();
    if missing.is_empty() {
        return (uses, missing, reasons);
    }
    // Deliberately left out: subscriptions exist, none includes the project, and one of them
    // chose its projects.
    let enabled: Vec<&AttentionSubscription> = input
        .subscriptions
        .iter()
        .filter(|subscription| {
            subscription.enabled
                && subscription.scope != SubscriptionScope::Unknown
                && subscription.cadence != DigestCadence::Unknown
                && subscription.destination != DigestDestination::Unknown
        })
        .collect();
    if uses.is_empty()
        && let Some(choice) = enabled
            .iter()
            .find(|subscription| subscription.scope != SubscriptionScope::All)
    {
        reasons.push(Reason {
            verdict: Verdict::Choice,
            headline: "Your choice".into(),
            text: format!(
                "Your digests leave out {project}, for example “{}”.",
                choice.name
            ),
            fix: Fix::Subscription(choice.id.clone()),
        });
        return (uses, missing, reasons);
    }
    // Missing kinds that a covering digest would deliver if it worked.
    let mut undelivered: Vec<AttentionKind> = Vec::new();
    for digest in uses
        .iter()
        .filter(|digest| digest.health != DigestHealth::Working)
    {
        let kinds: Vec<AttentionKind> = missing
            .iter()
            .copied()
            .filter(|kind| digest.kinds.contains(kind) && !undelivered.contains(kind))
            .collect();
        if kinds.is_empty() {
            continue;
        }
        undelivered.extend(&kinds);
        let (headline, text, fix) = match digest.health {
            DigestHealth::Paused => (
                "Keep watching: your digest is paused".to_owned(),
                format!("Your digest “{}” is paused.", digest.name),
                Fix::Notifications,
            ),
            DigestHealth::Unsendable => (
                "Keep watching: digests are not sent".to_owned(),
                format!(
                    "Digests are not sent: {}.",
                    input
                        .destinations
                        .unavailable(digest.destination)
                        .map_or("the destination is not available", |reason| reason.reason())
                ),
                Fix::Notifications,
            ),
            DigestHealth::Failing => (
                "Keep watching: your digest is not delivered".to_owned(),
                format!("Your digest “{}” could not be sent.", digest.name),
                Fix::Notifications,
            ),
            DigestHealth::Unknown | DigestHealth::Working => (
                "Keep watching: your digest is not understood".to_owned(),
                format!(
                    "Your digest “{}” was saved by a newer ArtiDezi; edit it to save it again.",
                    digest.name
                ),
                Fix::Subscription(digest.id.clone()),
            ),
        };
        // Every digest is unsendable for the same reason; say it once.
        if !reasons.iter().any(|reason: &Reason| reason.text == text) {
            reasons.push(Reason {
                verdict: Verdict::Delivery,
                headline,
                text,
                fix,
            });
        }
    }
    let absent: Vec<AttentionKind> = missing
        .iter()
        .copied()
        .filter(|kind| !undelivered.contains(kind))
        .collect();
    if !absent.is_empty() {
        let reason = match working.first() {
            Some(digest) => Reason {
                verdict: Verdict::Digest,
                headline: format!("Add {} to a digest", quoted_kinds(&absent)),
                text: format!(
                    "No digest of yours sends {} from {project}.",
                    quoted_kinds(&absent)
                ),
                fix: Fix::Subscription(digest.id.clone()),
            },
            None if uses.is_empty() => Reason {
                verdict: Verdict::Digest,
                headline: "Add a digest".into(),
                text: format!("No digest of yours includes {project}."),
                fix: Fix::NewSubscription,
            },
            None => Reason {
                verdict: Verdict::Digest,
                headline: format!("Add {} to a digest", quoted_kinds(&absent)),
                text: format!(
                    "No digest of yours sends {} from {project}.",
                    quoted_kinds(&absent)
                ),
                fix: Fix::Subscription(uses[0].id.clone()),
            },
        };
        reasons.push(reason);
    }
    (uses, missing, reasons)
}

/// The preview for every repository of the projects the user can read, by project and repository.
pub fn preview(input: &CoverageInput<'_>) -> Vec<RepositoryCoverage> {
    let settings = input.config.instance.attention.observation;
    let max_age = stale_after(settings.interval_seconds);
    let renovate_max_age = i64::from(settings.renovate_interval_seconds) + max_age;
    let mut rows = Vec::new();
    let mut projects: Vec<&String> = input.projects.iter().collect();
    projects.sort();
    projects.dedup();
    for project in projects {
        let Some(definition) = input.config.projects.get(project) else {
            continue;
        };
        let observe = input.config.observation_of(project);
        let discovery = definition.pull_requests.as_ref();
        for (repository_id, repository) in &definition.repositories {
            let key = repository_key(&repository.forge, &repository.remote);
            let discovered = discovery.is_some_and(|discovery| {
                discovery.repositories.iter().any(|id| id == repository_id)
            });
            let signal = |name: &str| {
                input
                    .signals
                    .iter()
                    .find(|signal| signal.repository == key && signal.signal == name)
            };
            let record = input
                .repositories
                .iter()
                .find(|observed| observed.key == key);
            let mut reasons: Vec<Reason> = Vec::new();

            // Decisions and stuck work.
            let assessment = if !discovered {
                reasons.push(Reason {
                    verdict: Verdict::NotObserved,
                    headline: "Keep watching: not observed".into(),
                    text: format!(
                        "{project} does not discover pull requests in this repository, so ArtiDezi \
                         reads none of its activity."
                    ),
                    fix: Fix::Project,
                });
                Check::new(CheckState::Gap, "Not observed", None)
            } else {
                let assessing: Vec<_> = discovery
                    .map(|discovery| discovery.handlers.as_slice())
                    .unwrap_or_default()
                    .iter()
                    .filter(|handler| handler.action == PullRequestAction::Assess)
                    .collect();
                if assessing.is_empty() {
                    Check::new(
                        CheckState::Neutral,
                        "Not assessed",
                        Some("Bot pull requests arrive as From people".into()),
                    )
                } else if assessing
                    .iter()
                    .any(|handler| handler.mode == PullRequestMode::DryRun)
                {
                    reasons.push(Reason {
                        verdict: Verdict::NotObserved,
                        headline: "Keep watching: assessments are a dry run".into(),
                        text: "A dry-run assessment raises no review or merge item, so its pull \
                               request needs you as before."
                            .into(),
                        fix: Fix::Project,
                    });
                    Check::new(
                        CheckState::Gap,
                        "Dry run",
                        Some("No review or merge items".into()),
                    )
                } else {
                    // Assessed in a dry run before the handlers published: nothing was published
                    // and the head is not assessed again by itself, so nothing reports them.
                    let left = input
                        .dry_runs
                        .iter()
                        .filter(|source| {
                            source.project == *project
                                && source.repository_id == *repository_id
                                && !source.closed
                                && !source.paused
                                && source.hold.is_none()
                                && source.target_conflict.is_none()
                        })
                        .count();
                    let mut check = None;
                    if left > 0 {
                        reasons.push(Reason {
                            verdict: Verdict::NotObserved,
                            headline: "Keep watching: assessments are a dry run".into(),
                            text: if left == 1 {
                                "1 open pull request was assessed in a dry run, which raises no \
                                 review or merge item; evaluate it again to publish."
                                    .into()
                            } else {
                                format!(
                                    "{left} open pull requests were assessed in a dry run, which \
                                     raises no review or merge item; evaluate them again to \
                                     publish."
                                )
                            },
                            fix: Fix::IncomingChanges,
                        });
                        check = Some(Check::new(
                            CheckState::Gap,
                            "Dry run",
                            Some(if left == 1 {
                                "1 open pull request".into()
                            } else {
                                format!("{left} open pull requests")
                            }),
                        ));
                    }
                    if input.discovery_paused {
                        reasons.push(Reason {
                            verdict: Verdict::Behind,
                            headline: BEHIND.into(),
                            text: "Automatic work is paused: new pull requests are not assessed \
                                   until it resumes."
                                .into(),
                            fix: Fix::Workers,
                        });
                        check.get_or_insert(Check::new(
                            CheckState::Behind,
                            "Paused",
                            Some("New pull requests wait".into()),
                        ));
                    }
                    check.unwrap_or_else(|| Check::new(CheckState::Covered, "Assessed", None))
                }
            };

            // Issues and pull requests: every observed signal depends on their listing.
            let threads = discovered.then(|| {
                let threads = signal(SIGNAL_THREADS);
                // Before its first listing, a failing or unsupported read says why; anything else
                // has not been read yet.
                let enrolled = record.is_some_and(|record| record.enrolled_at.is_some());
                let failed = threads.is_some_and(|signal| {
                    matches!(
                        signal.status,
                        SignalStatus::Failing | SignalStatus::Unsupported
                    )
                });
                let problem = if !enrolled && !failed {
                    signal_problem(None, SIGNAL_THREADS, max_age, input.now)
                } else {
                    signal_problem(threads, SIGNAL_THREADS, max_age, input.now)
                };
                (threads, problem)
            });
            let mut threads_reported = false;
            let mut threads_check = |reasons: &mut Vec<Reason>| -> Option<Check> {
                let (_, problem) = threads.as_ref()?;
                let (check, reason) = problem.clone()?;
                if !threads_reported {
                    reasons.push(reason);
                    threads_reported = true;
                }
                Some(check)
            };

            // Activity from people.
            let people = if !discovered {
                Check::new(CheckState::Gap, "Not observed", None)
            } else if !observe.people {
                reasons.push(Reason {
                    verdict: Verdict::NotObserved,
                    headline: "Keep watching: not fully observed".into(),
                    text: format!("{project} does not observe activity from people."),
                    fix: Fix::Project,
                });
                Check::new(CheckState::Gap, "Off", None)
            } else if let Some(check) = threads_check(&mut reasons) {
                check
            } else if record.is_none_or(|record| record.people_enrolled_at.is_none()) {
                let (check, reason) =
                    signal_problem(None, SIGNAL_COMMENTS, max_age, input.now).unwrap();
                reasons.push(reason);
                check
            } else {
                let mut check = None;
                // Target branches decide whether a bot's pull request is assessed; one not read
                // yet counts as the configured branch, so must be current too.
                for name in [SIGNAL_COMMENTS, SIGNAL_REVIEWS, SIGNAL_TARGETS] {
                    if let Some((found, reason)) =
                        signal_problem(signal(name), name, max_age, input.now)
                    {
                        reasons.push(reason);
                        check.get_or_insert(found);
                    }
                }
                let overflowing = input.overflowing.get(&key).copied().unwrap_or(0);
                if overflowing > 0 {
                    reasons.push(Reason {
                        verdict: Verdict::NotObserved,
                        headline: "Keep watching: not fully observed".into(),
                        text: if overflowing == 1 {
                            format!(
                                "1 open thread has more than {} replies, too many to follow, \
                                 and gives no item.",
                                StoredThread::REPLY_LIMIT
                            )
                        } else {
                            format!(
                                "{overflowing} open threads have more than {} replies, too many \
                                 to follow, and give no item.",
                                StoredThread::REPLY_LIMIT
                            )
                        },
                        fix: Fix::None,
                    });
                    check.get_or_insert(Check::new(
                        CheckState::Gap,
                        "Long threads",
                        Some(format!("{overflowing} not followed")),
                    ));
                }
                check.unwrap_or_else(|| covered("Observed", signal(SIGNAL_COMMENTS), input.now))
            };

            // Renovate health.
            let renovate = if !discovered {
                Check::new(CheckState::Gap, "Not observed", None)
            } else if !observe.renovate {
                // The project's choice, such as a repository without Renovate: not a gap.
                Check::new(CheckState::Neutral, "Not observed by choice", None)
            } else if let Some(check) = threads_check(&mut reasons) {
                check
            } else {
                let health = signal(SIGNAL_RENOVATE);
                let dashboard = record.and_then(|record| record.renovate.dashboard);
                let no_dashboard = |reasons: &mut Vec<Reason>| {
                    reasons.push(Reason {
                        verdict: Verdict::NotObserved,
                        headline: "Keep watching: Renovate health unknown".into(),
                        text: "No Renovate Dependency Dashboard was found, so ArtiDezi cannot \
                               tell whether Renovate works here."
                            .into(),
                        fix: Fix::RenovateDashboard,
                    });
                    Check::new(CheckState::Gap, "No dashboard", None)
                };
                match health.map(|signal| signal.status) {
                    Some(SignalStatus::Unknown) => no_dashboard(&mut reasons),
                    _ => match signal_problem(health, SIGNAL_RENOVATE, renovate_max_age, input.now)
                    {
                        Some((check, reason)) => {
                            reasons.push(reason);
                            check
                        }
                        // A configuration issue alone is health too, but without a dashboard a
                        // stopped Renovate cannot be told from a quiet one.
                        None => match dashboard {
                            Some(number) => Check::new(
                                CheckState::Covered,
                                "Observed",
                                Some(format!("Dashboard #{number}")),
                            ),
                            None => no_dashboard(&mut reasons),
                        },
                    },
                }
            };

            // The user's digests.
            let required = required_kinds(discovered && observe.people);
            let (digests, missing, digest_reasons) = digest_reasons(input, project, &required);
            reasons.extend(digest_reasons);

            // The worst reason decides; the user's own exclusion overrides everything.
            reasons.sort_by_key(|reason| std::cmp::Reverse(reason.verdict));
            let (verdict, headline) = reasons.first().map_or_else(
                || (Verdict::Safe, "Safe to unwatch".to_owned()),
                |reason| (reason.verdict, reason.headline.clone()),
            );
            rows.push(RepositoryCoverage {
                project: project.clone(),
                repository_id: repository_id.clone(),
                forge: repository.forge.clone(),
                remote: repository.remote.clone(),
                assessment,
                people,
                renovate,
                digests,
                missing,
                verdict,
                headline,
                reasons,
            });
        }
    }
    rows
}

#[cfg(test)]
#[path = "coverage/tests.rs"]
mod tests;
