// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Observation-only attention: enrollment, forge load, pause independence and Renovate health.

use super::*;
use artidezi_config::model::{PullRequestAction, PullRequestDiscovery, PullRequestHandler};
use artidezi_contract::time::{SignedDuration, Timestamp};
use artidezi_forge::{Actor, MergeRequestReview, ObservedComment, ObservedThread, ReviewState};

const DAY: i64 = 86_400;

fn watch(w: &mut World) {
    w.orchestrator
        .config
        .forges
        .get_mut("fake")
        .unwrap()
        .automation_logins = vec!["updater".into()];
    w.orchestrator
        .config
        .projects
        .get_mut("roles")
        .unwrap()
        .pull_requests = Some(PullRequestDiscovery {
        app_sources: Default::default(),
        poll_interval_seconds: 60,
        settle_seconds: 0,
        max_runs_per_pull_request: 2,
        max_active_tasks: 1,
        repositories: vec!["role".into()],
        ci_log_context: Default::default(),
        retries: Default::default(),
        handlers: vec![PullRequestHandler {
            adaptation_action: Default::default(),
            target_conflicts: Default::default(),
            safe_verdict_action: Default::default(),
            safe_verdict_checks: Default::default(),
            mode: Default::default(),
            id: "renovate".into(),
            agent_profile: None,
            authors: Some(vec!["renovate[bot]".into()]),
            author_regex: None,
            title_regex: None,
            catch_all: false,
            action: PullRequestAction::Assess,
            wait_for_checks_to_finish: false,
            require_successful_checks: false,
            ci_context: Default::default(),
            instructions: "Assess the update.".into(),
        }],
    });
}

fn thread(number: u64, author: &str, title: &str, created: Timestamp) -> ObservedThread {
    ObservedThread {
        number,
        pull_request: false,
        title: title.into(),
        body: String::new(),
        author: Actor {
            login: author.into(),
            bot: author.ends_with("[bot]"),
        },
        open: true,
        merged: false,
        draft: false,
        created_at: created,
        updated_at: created,
        closed_at: None,
        comments: 0,
    }
}

fn pull(number: u64, author: &str, created: Timestamp) -> ObservedThread {
    ObservedThread {
        pull_request: true,
        ..thread(number, author, "Update dependency", created)
    }
}

fn comment(id: u64, number: u64, author: &str, at: Timestamp) -> ObservedComment {
    ObservedComment {
        id,
        number,
        author: Actor {
            login: author.into(),
            bot: false,
        },
        created_at: at,
        updated_at: at,
    }
}

fn items(w: &mut World, now: Timestamp) -> Vec<(String, AttentionKind, String)> {
    w.orchestrator.project_attention_at(now).unwrap();
    let mut items: Vec<_> = w
        .orchestrator
        .db
        .list_attention_items()
        .unwrap()
        .into_iter()
        .filter(|item| item.subject.starts_with("people:") || item.subject.starts_with("renovate:"))
        .map(|item| (item.subject, item.kind, item.reason))
        .collect();
    items.sort();
    items
}

fn people(number: u64, reason: &str) -> (String, AttentionKind, String) {
    (
        format!("people:roles/role#{number}"),
        AttentionKind::People,
        reason.into(),
    )
}

/// Runs observation until the repository's next pass, as maintenance ticks would.
fn observe(w: &mut World, now: Timestamp) {
    let errors = w.orchestrator.observe_repositories_at(now).unwrap();
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn observation_enrolls_quietly_then_reports_people_while_paused_and_forgets_unwatched() {
    let mut w = World::new();
    watch(&mut w);
    let t0 = Timestamp::from_unix_seconds(Timestamp::now().unix_seconds()).unwrap();
    let past = t0 - SignedDuration::from_secs(40 * DAY);
    // Before enrollment: an unanswered issue, an answered one, a covered and an uncovered bot
    // pull request, and Renovate's dashboard, all quiet for 40 days.
    w.forge
        .put_thread("org/role", thread(1, "ann", "Crash on start", past));
    w.forge.put_thread(
        "org/role",
        ObservedThread {
            comments: 1,
            ..thread(2, "bob", "Question", past)
        },
    );
    w.forge.add_comment(
        "org/role",
        comment(10, 2, "carol", past + SignedDuration::from_secs(60)),
    );
    w.forge
        .put_thread("org/role", pull(3, "renovate[bot]", past));
    w.forge
        .put_thread("org/role", pull(4, "dependabot[bot]", past));
    w.forge.put_thread(
        "org/role",
        thread(5, "renovate[bot]", "Dependency Dashboard", past),
    );
    // Activity by a configured automation account is no person's.
    w.forge.put_thread("org/role", pull(6, "updater", past));

    // The first pass is due within two minutes of the repository being watched.
    observe(&mut w, t0);
    let enrolled = t0 + SignedDuration::from_secs(120);
    observe(&mut w, enrolled);
    let enrollment_requests = w.forge.observation_requests();
    // The open listing, the comments since enrollment, one thread's earlier comments and the
    // target branches of the three bot pull requests.
    assert_eq!(enrollment_requests, 6);
    assert_eq!(
        items(&mut w, enrolled),
        vec![
            people(1, "backlog"),
            people(4, "uncovered_bot"),
            people(6, "uncovered_bot"),
            (
                "renovate:roles/role:run".into(),
                AttentionKind::Stuck,
                "renovate_stale".into()
            ),
        ]
    );
    // What was open at enrollment waits its grace period from then on.
    let backlog = w
        .orchestrator
        .db
        .list_attention_items()
        .unwrap()
        .into_iter()
        .find(|item| item.subject == "people:roles/role#1")
        .unwrap();
    assert_eq!(backlog.opened_at, enrolled);
    assert_eq!(
        backlog.eligible_at,
        enrolled + SignedDuration::from_secs(3_600)
    );
    assert_eq!(
        backlog.details.forge_url.as_deref(),
        Some("http://fake.invalid/org/role/issues/1")
    );
    let signals = w.orchestrator.db.list_observation_signals().unwrap();
    let status = |name: &str| {
        signals
            .iter()
            .find(|signal| signal.signal == name)
            .map(|signal| signal.status)
    };
    assert_eq!(status("threads"), Some(SignalStatus::Current));
    assert_eq!(status("comments"), Some(SignalStatus::Current));
    assert_eq!(status("renovate"), Some(SignalStatus::Current));

    // A quiet pass costs two listings; nothing is read before the interval.
    observe(&mut w, enrolled + SignedDuration::from_secs(300));
    assert_eq!(w.forge.observation_requests(), enrollment_requests);
    let second = enrolled + SignedDuration::from_secs(601);
    observe(&mut w, second);
    assert_eq!(w.forge.observation_requests(), enrollment_requests + 2);

    // Automatic work paused: observation and the projection go on.
    w.orchestrator
        .db
        .set_discovery_paused(true, "test")
        .unwrap();
    let opened = second + SignedDuration::from_secs(30);
    w.forge
        .put_thread("org/role", thread(7, "dave", "Feature idea", opened));
    w.forge
        .add_comment("org/role", comment(11, 3, "ann", opened));
    w.forge.add_review(
        "org/role",
        4,
        MergeRequestReview {
            state: ReviewState::ChangesRequested,
            id: 12,
            author_login: "erin".into(),
            head_commit: artidezi_contract::common::CommitSha("a".repeat(40)),
            body: "This breaks the build.".into(),
            submitted_at: Some(opened),
            author_bot: false,
        },
    );
    let third = second + SignedDuration::from_secs(601);
    w.orchestrator.tick_at(third).unwrap();
    let now = items(&mut w, third);
    assert!(now.contains(&people(7, "new_issue")), "{now:?}");
    assert!(now.contains(&people(3, "bot_comment")), "{now:?}");
    assert!(now.contains(&people(4, "changes_requested")), "{now:?}");

    // Someone answering the new issue resolves it on the next pass.
    w.forge.add_comment(
        "org/role",
        comment(13, 7, "ann", third + SignedDuration::from_secs(10)),
    );
    let fourth = third + SignedDuration::from_secs(601);
    observe(&mut w, fourth);
    assert!(!items(&mut w, fourth).contains(&people(7, "new_issue")));

    // A failed listing keeps the evidence and reports the signal as failing.
    w.forge.fail_next_observation("org/role");
    let fifth = fourth + SignedDuration::from_secs(601);
    let errors = w.orchestrator.observe_repositories_at(fifth).unwrap();
    assert_eq!(errors.len(), 1);
    assert!(items(&mut w, fifth).contains(&people(4, "changes_requested")));
    let threads = w
        .orchestrator
        .db
        .list_observation_signals()
        .unwrap()
        .into_iter()
        .find(|signal| signal.signal == "threads")
        .unwrap();
    assert_eq!(threads.status, SignalStatus::Failing);
    assert!(threads.last_success_at.is_some());

    // No project watches it any more: its records and items go.
    w.orchestrator
        .config
        .projects
        .get_mut("roles")
        .unwrap()
        .pull_requests = None;
    observe(&mut w, fifth + SignedDuration::from_secs(1));
    assert!(
        w.orchestrator
            .db
            .list_observed_repositories()
            .unwrap()
            .is_empty()
    );
    assert!(items(&mut w, fifth + SignedDuration::from_secs(1)).is_empty());
}

#[test]
fn projects_can_turn_observation_signals_off() {
    let mut w = World::new();
    watch(&mut w);
    let t0 = Timestamp::from_unix_seconds(Timestamp::now().unix_seconds()).unwrap();
    w.forge
        .put_thread("org/role", thread(1, "ann", "Crash on start", t0));
    let project = w.orchestrator.config.projects.get_mut("roles").unwrap();
    project.attention = Some(artidezi_config::model::ProjectAttention {
        observe: artidezi_config::model::ProjectObservation {
            people: false,
            renovate: false,
        },
        ..Default::default()
    });
    observe(&mut w, t0 + SignedDuration::from_secs(200));
    assert_eq!(w.forge.observation_requests(), 0, "nothing is read");
    assert!(
        w.orchestrator
            .db
            .list_observed_repositories()
            .unwrap()
            .is_empty()
    );
}

/// Enrolls the watched repository with nothing open and returns the enrollment time.
fn enroll(w: &mut World) -> Timestamp {
    watch(w);
    let t0 = Timestamp::from_unix_seconds(Timestamp::now().unix_seconds()).unwrap();
    observe(w, t0);
    let enrolled = t0 + SignedDuration::from_secs(120);
    observe(w, enrolled);
    assert!(
        w.orchestrator
            .db
            .list_observed_repositories()
            .unwrap()
            .iter()
            .all(|repository| repository.enrolled_at.is_some())
    );
    enrolled
}

fn item(w: &World, subject: &str) -> artidezi_store::model::AttentionItem {
    w.orchestrator
        .db
        .list_attention_items()
        .unwrap()
        .into_iter()
        .find(|item| item.subject == subject)
        .unwrap_or_else(|| panic!("no item {subject}"))
}

#[test]
fn waiting_long_for_a_reply_keeps_the_item_and_its_snooze() {
    let mut w = World::new();
    let enrolled = enroll(&mut w);
    let opened = enrolled + SignedDuration::from_secs(10);
    w.forge
        .put_thread("org/role", thread(7, "dave", "Feature idea", opened));
    let pass = enrolled + SignedDuration::from_secs(601);
    observe(&mut w, pass);
    assert_eq!(items(&mut w, pass), vec![people(7, "new_issue")]);
    let before = item(&w, "people:roles/role#7");
    assert_eq!(before.needed(), "New issue");
    let snooze_until = pass + SignedDuration::from_secs(30 * DAY);
    w.orchestrator
        .db
        .snooze_attention(
            "reader",
            &before.subject,
            before.episode,
            before.revision,
            Some(snooze_until),
            pass,
        )
        .unwrap();

    // Three days later, the author still waits: shown as waiting for a reply, but the item is
    // about the same, so its snooze holds and digests do not see it as new.
    let later = opened + SignedDuration::from_secs(3 * DAY);
    items(&mut w, later);
    let after = item(&w, "people:roles/role#7");
    assert_eq!(after.needed(), "Waiting for a reply");
    assert_eq!(
        (after.episode, after.revision, after.reason.as_str()),
        (before.episode, before.revision, "new_issue")
    );
    let snoozes = w.orchestrator.db.list_attention_snoozes("reader").unwrap();
    assert_eq!(snoozes.len(), 1);
    assert_eq!(snoozes[0].until, Some(snooze_until));
}

fn signal(w: &World, name: &str) -> SignalStatus {
    w.orchestrator
        .db
        .list_observation_signals()
        .unwrap()
        .into_iter()
        .find(|signal| signal.signal == name)
        .unwrap()
        .status
}

#[test]
fn reconciliation_keeps_items_while_reviews_are_read_again() {
    let mut w = World::new();
    watch(&mut w);
    let t0 = Timestamp::from_unix_seconds(Timestamp::now().unix_seconds()).unwrap();
    let past = t0 - SignedDuration::from_secs(40 * DAY);
    // More open pull requests than one pass reads reviews of.
    for number in 1..=21 {
        w.forge.put_thread("org/role", pull(number, "ann", past));
    }
    observe(&mut w, t0);
    let enrolled = t0 + SignedDuration::from_secs(120);
    observe(&mut w, enrolled);
    assert_eq!(signal(&w, "reviews"), SignalStatus::CatchingUp);
    let second = enrolled + SignedDuration::from_secs(601);
    observe(&mut w, second);
    assert_eq!(signal(&w, "reviews"), SignalStatus::Current);
    let mut backlog: Vec<_> = (1..=21).map(|n| people(n, "backlog")).collect();
    backlog.sort();
    assert_eq!(items(&mut w, second), backlog);
    let before = w.orchestrator.db.list_attention_items().unwrap();
    let snoozed = item(&w, "people:roles/role#21");
    w.orchestrator
        .db
        .snooze_attention(
            "reader",
            &snoozed.subject,
            snoozed.episode,
            snoozed.revision,
            Some(second + SignedDuration::from_secs(30 * DAY)),
            second,
        )
        .unwrap();

    // The daily complete listing marks every review for reading again, a pass reads 20, and
    // what was read before still counts for the rest: nothing resolves, nothing reopens.
    let full = enrolled + SignedDuration::from_secs(DAY + 1);
    observe(&mut w, full);
    assert_eq!(signal(&w, "reviews"), SignalStatus::CatchingUp);
    assert_eq!(items(&mut w, full), backlog);
    assert_eq!(w.orchestrator.db.list_attention_items().unwrap(), before);
    assert_eq!(
        w.orchestrator
            .db
            .list_attention_snoozes("reader")
            .unwrap()
            .len(),
        1
    );

    // A failed review read keeps the evidence too.
    w.forge.fail_next_reviews("org/role");
    let failed = full + SignedDuration::from_secs(601);
    let errors = w.orchestrator.observe_repositories_at(failed).unwrap();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(signal(&w, "reviews"), SignalStatus::Failing);
    assert_eq!(w.orchestrator.db.list_attention_items().unwrap(), before);
    let caught_up = failed + SignedDuration::from_secs(601);
    observe(&mut w, caught_up);
    assert_eq!(signal(&w, "reviews"), SignalStatus::Current);
    items(&mut w, caught_up);
    assert_eq!(w.orchestrator.db.list_attention_items().unwrap(), before);
}

#[test]
fn requests_on_bot_pull_requests_from_before_enrollment_are_not_hidden() {
    let mut w = World::new();
    watch(&mut w);
    let t0 = Timestamp::from_unix_seconds(Timestamp::now().unix_seconds()).unwrap();
    let past = t0 - SignedDuration::from_secs(10 * DAY);
    let later = past + SignedDuration::from_secs(60);
    // Covered Renovate pull requests: one with a person's unanswered question, one with a
    // change request, one whose question was answered before enrollment.
    for number in 1..=3 {
        w.forge
            .put_thread("org/role", pull(number, "renovate[bot]", past));
    }
    w.forge
        .add_comment("org/role", comment(10, 1, "ann", later));
    w.forge.add_review(
        "org/role",
        2,
        MergeRequestReview {
            state: ReviewState::ChangesRequested,
            id: 11,
            author_login: "erin".into(),
            head_commit: artidezi_contract::common::CommitSha("a".repeat(40)),
            body: "Not this major version.".into(),
            submitted_at: Some(later),
            author_bot: false,
        },
    );
    w.forge
        .add_comment("org/role", comment(12, 3, "ann", later));
    w.forge.add_comment(
        "org/role",
        comment(13, 3, "bob", later + SignedDuration::from_secs(60)),
    );
    observe(&mut w, t0);
    let enrolled = t0 + SignedDuration::from_secs(120);
    observe(&mut w, enrolled);
    assert_eq!(
        items(&mut w, enrolled),
        vec![people(1, "bot_comment"), people(2, "changes_requested")]
    );
    // They wait their grace period from enrollment, not from when they were asked.
    let asked = item(&w, "people:roles/role#1");
    assert_eq!(asked.opened_at, enrolled);
    assert_eq!(
        asked.details.forge_url.as_deref(),
        Some("http://fake.invalid/org/role/pulls/1")
    );
}

#[test]
fn comments_read_before_their_thread_is_listed_are_not_lost() {
    let mut w = World::new();
    let enrolled = enroll(&mut w);
    // An issue is opened and answered between one pass's issue listing and its comment
    // listing: the comment arrives before any listing reported its thread.
    let opened = enrolled + SignedDuration::from_secs(300);
    let answered = opened + SignedDuration::from_secs(60);
    w.forge
        .add_comment("org/role", comment(20, 8, "bob", answered));
    // The author thanks them; the comment watermark moves past the answer.
    let thanked = answered + SignedDuration::from_secs(30);
    w.forge
        .add_comment("org/role", comment(21, 8, "dave", thanked));
    let pass = enrolled + SignedDuration::from_secs(601);
    observe(&mut w, pass);
    w.forge.put_thread(
        "org/role",
        ObservedThread {
            comments: 2,
            updated_at: thanked,
            ..thread(8, "dave", "Question", opened)
        },
    );
    // Listed on the next pass, its conversation is read again: it was answered, so no item.
    let next = pass + SignedDuration::from_secs(601);
    observe(&mut w, next);
    assert_eq!(items(&mut w, next), vec![]);
    let stored = w
        .orchestrator
        .db
        .list_observed_threads(None)
        .unwrap()
        .into_iter()
        .find(|thread| thread.number == 8)
        .unwrap();
    assert!(stored.history_known && !stored.baseline);
    assert_eq!(stored.activity.len(), 2);
    assert!(
        w.orchestrator.db.list_observed_repositories().unwrap()[0]
            .unlisted_comments
            .is_empty()
    );
}

#[test]
fn retargeted_bot_pull_requests_lose_their_handler_while_paused() {
    let mut w = World::new();
    watch(&mut w);
    let t0 = Timestamp::from_unix_seconds(Timestamp::now().unix_seconds()).unwrap();
    let past = t0 - SignedDuration::from_secs(DAY);
    w.forge
        .put_thread("org/role", pull(1, "renovate[bot]", past));
    observe(&mut w, t0);
    let enrolled = t0 + SignedDuration::from_secs(120);
    observe(&mut w, enrolled);
    assert_eq!(items(&mut w, enrolled), vec![], "covered");

    // Automatic work is paused, so discovery shares no listing; the pull request is retargeted.
    w.orchestrator
        .db
        .set_discovery_paused(true, "test")
        .unwrap();
    let retargeted = enrolled + SignedDuration::from_secs(60);
    w.forge
        .retarget_thread("org/role", 1, "release-1", retargeted);
    let pass = enrolled + SignedDuration::from_secs(601);
    w.orchestrator.tick_at(pass).unwrap();
    assert_eq!(items(&mut w, pass), vec![people(1, "uncovered_bot")]);
}

fn signal_detail(w: &World, name: &str) -> String {
    w.orchestrator
        .db
        .list_observation_signals()
        .unwrap()
        .into_iter()
        .find(|signal| signal.signal == name)
        .and_then(|signal| signal.detail)
        .unwrap_or_default()
}

#[test]
fn a_thread_that_cannot_be_read_does_not_hold_up_the_others() {
    let mut w = World::new();
    watch(&mut w);
    let t0 = Timestamp::from_unix_seconds(Timestamp::now().unix_seconds()).unwrap();
    let past = t0 - SignedDuration::from_secs(10 * DAY);
    let later = past + SignedDuration::from_secs(60);
    // The oldest pull request's conversation and reviews are refused for good, as a forge
    // refuses one too large to observe; an issue behind it waits for an answer.
    w.forge.put_thread(
        "org/role",
        ObservedThread {
            comments: 1,
            ..pull(1, "ann", past)
        },
    );
    w.forge
        .add_comment("org/role", comment(10, 1, "bob", later));
    w.forge.fail_thread_reads("org/role", 1);
    w.forge.put_thread(
        "org/role",
        ObservedThread {
            comments: 1,
            ..thread(2, "dave", "Question", past)
        },
    );
    w.forge
        .add_comment("org/role", comment(11, 2, "dave", later));
    // Renovate pull requests: the newer one's target and reviews cannot be read.
    w.forge
        .put_thread("org/role", pull(3, "renovate[bot]", past));
    w.forge
        .put_thread("org/role", pull(4, "renovate[bot]", later));
    w.forge.fail_thread_reads("org/role", 4);

    observe(&mut w, t0);
    let enrolled = t0 + SignedDuration::from_secs(120);
    let errors = w.orchestrator.observe_repositories_at(enrolled).unwrap();
    // #1's history and reviews, #4's reviews and target.
    assert_eq!(errors.len(), 4, "{errors:?}");
    assert_eq!(items(&mut w, enrolled), vec![people(2, "backlog")]);
    let stored = |w: &World, number: u64| {
        w.orchestrator
            .db
            .list_observed_threads(None)
            .unwrap()
            .into_iter()
            .find(|thread| thread.number == number)
            .unwrap()
    };
    assert_eq!(stored(&w, 3).target_branch.as_deref(), Some("main"));
    assert!(stored(&w, 3).reviews_read_at.is_some());
    assert!(!stored(&w, 1).history_known);
    // Coverage stays incomplete, and says which thread keeps failing.
    assert_eq!(signal(&w, "comments"), SignalStatus::CatchingUp);
    assert!(
        signal_detail(&w, "comments").contains("#1"),
        "{}",
        signal_detail(&w, "comments")
    );
    assert_eq!(signal(&w, "reviews"), SignalStatus::CatchingUp);
    assert!(signal_detail(&w, "reviews").contains("2 keep failing"));
    // #4's target is unknown, and an unread target counts as the configured branch, so coverage
    // must wait for it too.
    assert_eq!(signal(&w, "targets"), SignalStatus::CatchingUp);
    assert!(
        signal_detail(&w, "targets").contains("1 keep failing, such as #4"),
        "{}",
        signal_detail(&w, "targets")
    );

    // Each failure in a row doubles the wait before the next try: the next pass tries again,
    // the one after does not.
    let second = enrolled + SignedDuration::from_secs(601);
    let errors = w.orchestrator.observe_repositories_at(second).unwrap();
    assert_eq!(errors.len(), 4, "{errors:?}");
    assert_eq!(stored(&w, 1).read_failures["comments"].failures, 2);
    let third = second + SignedDuration::from_secs(601);
    observe(&mut w, third);
    let fourth = second + SignedDuration::from_secs(1_201);
    let errors = w.orchestrator.observe_repositories_at(fourth).unwrap();
    assert_eq!(errors.len(), 4, "{errors:?}");
    assert_eq!(items(&mut w, fourth), vec![people(2, "backlog")]);
}

#[test]
fn changed_bot_pull_requests_have_only_their_target_read() {
    let mut w = World::new();
    watch(&mut w);
    let t0 = Timestamp::from_unix_seconds(Timestamp::now().unix_seconds()).unwrap();
    let past = t0 - SignedDuration::from_secs(DAY);
    for number in 1..=5 {
        w.forge
            .put_thread("org/role", pull(number, "renovate[bot]", past));
    }
    observe(&mut w, t0);
    let enrolled = t0 + SignedDuration::from_secs(120);
    observe(&mut w, enrolled);

    // All five change, and two of them now target another branch.
    let changed = enrolled + SignedDuration::from_secs(60);
    for number in 1..=5 {
        let branch = if number <= 2 { "release-1" } else { "main" };
        w.forge.retarget_thread("org/role", number, branch, changed);
    }
    let requests = w.forge.observation_requests();
    let full_reads = w.forge.merge_request_reads();
    let pass = enrolled + SignedDuration::from_secs(601);
    observe(&mut w, pass);
    // The issue and comment listings, and one read of each pull request: no checks.
    assert_eq!(w.forge.observation_requests(), requests + 2 + 5);
    assert_eq!(w.forge.merge_request_reads(), full_reads);
    assert_eq!(
        items(&mut w, pass),
        vec![people(1, "uncovered_bot"), people(2, "uncovered_bot")]
    );
    assert_eq!(signal(&w, "targets"), SignalStatus::Current);
}

#[test]
fn reviews_read_after_the_comments_count_where_they_were_submitted() {
    let mut w = World::new();
    let enrolled = enroll(&mut w);
    let opened = enrolled + SignedDuration::from_secs(10);
    let after = |seconds: i64| opened + SignedDuration::from_secs(seconds);
    w.forge
        .put_thread("org/role", pull(9, "renovate[bot]", opened));
    // Carl reviews a covered Renovate pull request, then Ann and Bob answer each other, more
    // often than replies are kept.
    w.forge.add_review(
        "org/role",
        9,
        MergeRequestReview {
            state: ReviewState::Commented,
            id: 1,
            author_login: "carl".into(),
            head_commit: artidezi_contract::common::CommitSha("a".repeat(40)),
            body: "Why this version?".into(),
            submitted_at: Some(after(20)),
            author_bot: false,
        },
    );
    for n in 0..22 {
        let login = if n % 2 == 0 { "ann" } else { "bob" };
        w.forge
            .add_comment("org/role", comment(100 + n, 9, login, after(30 + n as i64)));
    }
    // The comments are read on a pass whose review listing fails.
    w.forge.fail_next_reviews("org/role");
    let pass = enrolled + SignedDuration::from_secs(601);
    let errors = w.orchestrator.observe_repositories_at(pass).unwrap();
    assert_eq!(errors.len(), 1, "{errors:?}");
    // Read on the next pass, Carl's review still came first: Bob's latest comment asks again.
    let next = pass + SignedDuration::from_secs(601);
    observe(&mut w, next);
    assert_eq!(items(&mut w, next), vec![people(9, "bot_comment")]);
}

#[test]
fn threads_closed_before_a_complete_listing_are_still_seen_closed() {
    let mut w = World::new();
    let enrolled = enroll(&mut w);
    let opened = enrolled + SignedDuration::from_secs(10);
    w.forge
        .put_thread("org/role", thread(7, "dave", "Feature idea", opened));
    let pass = enrolled + SignedDuration::from_secs(601);
    observe(&mut w, pass);
    assert_eq!(items(&mut w, pass), vec![people(7, "new_issue")]);
    // Before the daily complete listing, the issue is closed and another one is updated.
    let closed = pass + SignedDuration::from_secs(100);
    w.forge.put_thread(
        "org/role",
        ObservedThread {
            open: false,
            closed_at: Some(closed),
            updated_at: closed,
            ..thread(7, "dave", "Feature idea", opened)
        },
    );
    w.forge.put_thread(
        "org/role",
        ObservedThread {
            updated_at: closed + SignedDuration::from_secs(100),
            ..thread(8, "erin", "Question", opened)
        },
    );
    // The complete listing reports only the open one, so the closed one stays as it was...
    let full = enrolled + SignedDuration::from_secs(DAY + 1);
    observe(&mut w, full);
    assert_eq!(
        items(&mut w, full),
        vec![people(7, "new_issue"), people(8, "new_issue")]
    );
    // ...until the next incremental listing reports its closing.
    let next = full + SignedDuration::from_secs(601);
    observe(&mut w, next);
    assert_eq!(items(&mut w, next), vec![people(8, "new_issue")]);
}

#[test]
fn observing_only_renovate_reads_only_the_listings() {
    let mut w = World::new();
    watch(&mut w);
    let project = w.orchestrator.config.projects.get_mut("roles").unwrap();
    project.attention = Some(artidezi_config::model::ProjectAttention {
        observe: artidezi_config::model::ProjectObservation {
            people: false,
            renovate: true,
        },
        ..Default::default()
    });
    let t0 = Timestamp::from_unix_seconds(Timestamp::now().unix_seconds()).unwrap();
    let past = t0 - SignedDuration::from_secs(40 * DAY);
    let later = past + SignedDuration::from_secs(60);
    // A quiet dashboard, an issue from a person with a comment, and bot pull requests with a
    // person's review and comment, from before enrollment and after.
    w.forge.put_thread(
        "org/role",
        thread(1, "renovate[bot]", "Dependency Dashboard", past),
    );
    w.forge.put_thread(
        "org/role",
        ObservedThread {
            comments: 1,
            ..thread(2, "bob", "Question", past)
        },
    );
    w.forge
        .add_comment("org/role", comment(10, 2, "carol", later));
    w.forge
        .put_thread("org/role", pull(3, "renovate[bot]", past));
    w.forge.add_review(
        "org/role",
        3,
        MergeRequestReview {
            state: ReviewState::ChangesRequested,
            id: 11,
            author_login: "erin".into(),
            head_commit: artidezi_contract::common::CommitSha("a".repeat(40)),
            body: "Not this major version.".into(),
            submitted_at: Some(later),
            author_bot: false,
        },
    );
    observe(&mut w, t0);
    let enrolled = t0 + SignedDuration::from_secs(120);
    observe(&mut w, enrolled);
    let opened = enrolled + SignedDuration::from_secs(10);
    w.forge
        .put_thread("org/role", pull(4, "renovate[bot]", opened));
    w.forge.add_comment(
        "org/role",
        comment(12, 4, "ann", opened + SignedDuration::from_secs(10)),
    );
    let next = enrolled + SignedDuration::from_secs(601);
    observe(&mut w, next);
    // One listing per pass: no comments, histories, reviews or target branches.
    assert_eq!(w.forge.observation_requests(), 2);
    assert_eq!(w.forge.review_reads(), 0);
    assert_eq!(
        items(&mut w, next),
        vec![(
            "renovate:roles/role:run".into(),
            AttentionKind::Stuck,
            "renovate_stale".into()
        )]
    );
    assert_eq!(signal(&w, "renovate"), SignalStatus::Current);
}

fn observe_people(w: &mut World, people: bool) {
    let project = w.orchestrator.config.projects.get_mut("roles").unwrap();
    project.attention = Some(artidezi_config::model::ProjectAttention {
        observe: artidezi_config::model::ProjectObservation {
            people,
            renovate: true,
        },
        ..Default::default()
    });
}

#[test]
fn observing_people_again_enrolls_them_afresh() {
    let mut w = World::new();
    watch(&mut w);
    observe_people(&mut w, false);
    let t0 = Timestamp::from_unix_seconds(Timestamp::now().unix_seconds()).unwrap();
    let past = t0 - SignedDuration::from_secs(10 * DAY);
    w.forge
        .put_thread("org/role", thread(1, "ann", "Crash on start", past));
    for number in 2..=6 {
        w.forge
            .put_thread("org/role", thread(number, "bob", "Question", past));
    }
    observe(&mut w, t0);
    let enrolled = t0 + SignedDuration::from_secs(120);
    observe(&mut w, enrolled);

    // While nobody observes people, more comments are made than one listing reports: Ann
    // follows up on her issue, and Bob and Carol talk on theirs, Carol last.
    let mut id = 100;
    let start = enrolled + SignedDuration::from_secs(60);
    w.forge
        .add_comment("org/role", comment(id, 1, "ann", start));
    for number in 2..=6 {
        for n in 0..401 {
            id += 1;
            let at = start + SignedDuration::from_secs(id as i64 / 4);
            let author = if n % 2 == 0 { "carol" } else { "bob" };
            w.forge
                .add_comment("org/role", comment(id, number, author, at));
        }
    }
    let quiet = enrolled + SignedDuration::from_secs(601);
    observe(&mut w, quiet);
    assert!(items(&mut w, quiet).is_empty());
    // What nobody asks for says so, rather than looking current or failing.
    for name in ["comments", "reviews"] {
        assert_eq!(signal(&w, name), SignalStatus::NotObserved);
        assert_eq!(
            signal_detail(&w, name),
            "no project watching this repository observes people"
        );
    }

    // Observing people again starts from now: the comment listing is not refused, and the
    // history of each open thread is read instead, a few per pass.
    observe_people(&mut w, true);
    let again = quiet + SignedDuration::from_secs(601);
    observe(&mut w, again);
    assert_eq!(items(&mut w, again), vec![people(1, "backlog")]);
    assert_eq!(signal(&w, "comments"), SignalStatus::Current);
    // The signals' enrollment restarts with people's.
    for name in ["comments", "reviews"] {
        assert_eq!(signal_row(&w, name).enrolled_at, again, "{name}");
    }
    assert_eq!(
        signal_row(&w, "threads").enrolled_at,
        t0 + SignedDuration::from_secs(120)
    );
    // Answered since: resolved on the next pass.
    w.forge.add_comment(
        "org/role",
        comment(id + 1, 1, "dave", again + SignedDuration::from_secs(10)),
    );
    let next = again + SignedDuration::from_secs(601);
    observe(&mut w, next);
    assert!(items(&mut w, next).is_empty());
}

#[test]
fn dismissed_change_requests_no_longer_count() {
    let mut w = World::new();
    let enrolled = enroll(&mut w);
    let opened = enrolled + SignedDuration::from_secs(10);
    w.forge
        .put_thread("org/role", pull(1, "renovate[bot]", opened));
    w.forge.add_review(
        "org/role",
        1,
        MergeRequestReview {
            state: ReviewState::ChangesRequested,
            id: 11,
            author_login: "erin".into(),
            head_commit: artidezi_contract::common::CommitSha("a".repeat(40)),
            body: "Not this major version.".into(),
            submitted_at: Some(opened + SignedDuration::from_secs(10)),
            author_bot: false,
        },
    );
    let pass = enrolled + SignedDuration::from_secs(601);
    observe(&mut w, pass);
    assert_eq!(items(&mut w, pass), vec![people(1, "changes_requested")]);
    w.forge
        .dismiss_review("org/role", 1, 11, pass + SignedDuration::from_secs(10));
    let next = pass + SignedDuration::from_secs(601);
    observe(&mut w, next);
    assert!(items(&mut w, next).is_empty());
}

#[test]
fn deleted_comments_no_longer_count() {
    let mut w = World::new();
    let enrolled = enroll(&mut w);
    // Two Renovate pull requests: on one Bob answers Ann, on the other Ann asks something later.
    let opened = enrolled + SignedDuration::from_secs(10);
    let asked = opened + SignedDuration::from_secs(20);
    let answered = asked + SignedDuration::from_secs(20);
    for number in 1..=2 {
        w.forge
            .put_thread("org/role", pull(number, "renovate[bot]", opened));
    }
    w.forge.add_comment(
        "org/role",
        comment(30, 1, "ann", answered + SignedDuration::from_secs(20)),
    );
    w.forge
        .add_comment("org/role", comment(31, 2, "ann", asked));
    w.forge
        .add_comment("org/role", comment(32, 2, "bob", answered));
    let pass = enrolled + SignedDuration::from_secs(601);
    observe(&mut w, pass);
    assert_eq!(items(&mut w, pass), vec![people(1, "bot_comment")]);

    // Ann deletes her question, and the pull request is updated meanwhile: the next listing
    // reports one comment fewer, so its conversation is read again and nothing waits.
    w.forge
        .delete_comment("org/role", 30, Some(pass + SignedDuration::from_secs(60)));
    // Bob deletes his answer, and the update time stays, as on Forgejo: incremental listings,
    // which report what was updated since the newest update they reported, miss it.
    w.forge.delete_comment("org/role", 32, None);
    let next = pass + SignedDuration::from_secs(601);
    observe(&mut w, next);
    assert_eq!(items(&mut w, next), vec![]);

    // The daily complete listing reports every open thread's comments: Ann's question waits again.
    let full = enrolled + SignedDuration::from_secs(DAY + 1);
    observe(&mut w, full);
    assert_eq!(items(&mut w, full), vec![people(2, "bot_comment")]);
    assert_eq!(signal(&w, "comments"), SignalStatus::Current);
    assert_eq!(item(&w, "people:roles/role#2").opened_at, asked);
}

#[test]
fn backlog_shows_as_waiting_for_a_reply_from_enrollment() {
    let mut w = World::new();
    watch(&mut w);
    let t0 = Timestamp::from_unix_seconds(Timestamp::now().unix_seconds()).unwrap();
    let past = t0 - SignedDuration::from_secs(40 * DAY);
    w.forge
        .put_thread("org/role", thread(1, "ann", "Crash on start", past));
    observe(&mut w, t0);
    let enrolled = t0 + SignedDuration::from_secs(120);
    observe(&mut w, enrolled);
    assert_eq!(items(&mut w, enrolled), vec![people(1, "backlog")]);
    let before = item(&w, "people:roles/role#1");
    assert_eq!(before.needed(), "Open, no reply");

    // Three days after enrollment it shows as waiting for a reply; it is still backlog.
    let early = enrolled + SignedDuration::from_secs(3 * DAY - 1);
    items(&mut w, early);
    assert_eq!(item(&w, "people:roles/role#1").needed(), "Open, no reply");
    let later = enrolled + SignedDuration::from_secs(3 * DAY);
    items(&mut w, later);
    let after = item(&w, "people:roles/role#1");
    assert_eq!(after.needed(), "Waiting for a reply");
    assert_eq!(
        (after.episode, after.revision, after.reason.as_str()),
        (before.episode, before.revision, "backlog")
    );
}

#[test]
fn renovate_activity_outlives_forgotten_pull_requests() {
    let mut w = World::new();
    watch(&mut w);
    w.orchestrator
        .config
        .instance
        .attention
        .observation
        .renovate_stale_days = 60;
    let t0 = Timestamp::from_unix_seconds(Timestamp::now().unix_seconds()).unwrap();
    let past = t0 - SignedDuration::from_secs(40 * DAY);
    w.forge.put_thread(
        "org/role",
        thread(1, "renovate[bot]", "Dependency Dashboard", past),
    );
    w.forge.put_thread(
        "org/role",
        pull(2, "renovate[bot]", t0 - SignedDuration::from_secs(DAY)),
    );
    observe(&mut w, t0);
    let enrolled = t0 + SignedDuration::from_secs(120);
    observe(&mut w, enrolled);
    // Renovate's pull request is merged, then quiet: after 30 days it is forgotten.
    let merged = enrolled + SignedDuration::from_secs(60);
    w.forge.put_thread(
        "org/role",
        ObservedThread {
            open: false,
            merged: true,
            updated_at: merged,
            closed_at: Some(merged),
            ..pull(2, "renovate[bot]", t0 - SignedDuration::from_secs(DAY))
        },
    );
    let mut now = enrolled + SignedDuration::from_secs(601);
    observe(&mut w, now);
    for _ in 0..4 {
        now += SignedDuration::from_secs(8 * DAY);
        observe(&mut w, now);
    }
    assert!(
        w.orchestrator
            .db
            .list_observed_threads(Some("fake/org/role"))
            .unwrap()
            .iter()
            .all(|thread| thread.number != 2),
        "forgotten"
    );
    // Renovate health is checked again without it.
    now += SignedDuration::from_secs(DAY);
    observe(&mut w, now);
    // 33 days after its last activity Renovate is not stale yet, with a 60-day threshold.
    assert!(items(&mut w, now).is_empty(), "{:?}", items(&mut w, now));
}

fn signal_row(w: &World, name: &str) -> artidezi_store::model::ObservationSignal {
    w.orchestrator
        .db
        .list_observation_signals()
        .unwrap()
        .into_iter()
        .find(|signal| signal.signal == name)
        .unwrap()
}

/// Runs observation and returns the errors it reports.
fn observe_reporting(w: &mut World, now: Timestamp) -> Vec<String> {
    w.orchestrator.observe_repositories_at(now).unwrap()
}

#[test]
fn comments_too_many_for_one_listing_have_their_threads_read_again() {
    let mut w = World::new();
    let enrolled = enroll(&mut w);
    // Ann's issue waits; Bob's and Dave's issues wait too, and twelve conversations are going on.
    let opened = enrolled + SignedDuration::from_secs(10);
    w.forge
        .put_thread("org/role", thread(1, "ann", "Crash on start", opened));
    for number in 3..=14 {
        w.forge
            .put_thread("org/role", thread(number, "erin", "Question", opened));
    }
    w.forge
        .put_thread("org/role", thread(20, "bob", "Docs typo", opened));
    w.forge
        .put_thread("org/role", thread(21, "dave", "Feature idea", opened));
    let pass = enrolled + SignedDuration::from_secs(601);
    observe(&mut w, pass);
    let mut all: Vec<_> = [1, 20, 21]
        .into_iter()
        .chain(3..=14)
        .map(|number| people(number, "new_issue"))
        .collect();
    all.sort();
    assert_eq!(items(&mut w, pass), all);

    // While ArtiDezi is down for days, people write more comments than one listing reports:
    // Erin and Carol talk on twelve threads, Carol last; Carol answers Bob, and Dave follows up.
    let start = pass + SignedDuration::from_secs(DAY);
    let mut id = 100;
    for number in 3..=14 {
        for n in 0..170 {
            id += 1;
            let author = if n % 2 == 0 { "erin" } else { "carol" };
            let at = start + SignedDuration::from_secs(id as i64);
            w.forge
                .add_comment("org/role", comment(id, number, author, at));
        }
    }
    w.forge
        .add_comment("org/role", comment(id + 1, 20, "carol", start));
    w.forge
        .add_comment("org/role", comment(id + 2, 21, "dave", start));

    // The comment listing is refused once. Instead, the threads updated since are read again, a
    // few per pass, and their items stay meanwhile; the listing continues from now.
    let back = start + SignedDuration::from_secs(3 * DAY);
    let before = w.forge.observation_requests();
    let errors = observe_reporting(&mut w, back);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("too large to observe"), "{errors:?}");
    assert!(
        errors[0].contains("15 open threads updated since are read again"),
        "{errors:?}"
    );
    // The thread listing, the refused comment listing and ten conversations.
    assert_eq!(w.forge.observation_requests() - before, 12);
    assert_eq!(signal(&w, "comments"), SignalStatus::CatchingUp);
    let detail = signal_detail(&w, "comments");
    assert!(
        detail.contains("were more than one listing reports"),
        "{detail}"
    );
    assert!(detail.contains("5 threads to read again"), "{detail}");
    // Read: Ann's issue, updated after the watermark too, and nine conversations answered by
    // Carol. Not read yet: three conversations, #20 and #21, which keep their items as they were.
    assert_eq!(
        items(&mut w, back),
        vec![
            people(1, "new_issue"),
            people(12, "new_issue"),
            people(13, "new_issue"),
            people(14, "new_issue"),
            people(20, "new_issue"),
            people(21, "new_issue"),
        ]
    );

    // The next pass reads the rest: Bob was answered, Dave and Ann still wait, nothing is backlog.
    let next = back + SignedDuration::from_secs(601);
    let before = w.forge.observation_requests();
    observe(&mut w, next);
    assert_eq!(w.forge.observation_requests() - before, 2 + 5);
    assert_eq!(
        items(&mut w, next),
        vec![people(1, "new_issue"), people(21, "new_issue")]
    );
    assert_eq!(signal(&w, "comments"), SignalStatus::Current);
    assert_eq!(signal_detail(&w, "comments"), "");
    assert!(
        item(&w, "people:roles/role#21").details.waiting_for_reply,
        "Dave has waited days"
    );

    // Then quiet passes cost the two listings again, and new comments arrive as before.
    w.forge
        .add_comment("org/role", comment(id + 3, 1, "carol", next));
    let quiet = next + SignedDuration::from_secs(601);
    let before = w.forge.observation_requests();
    observe(&mut w, quiet);
    assert_eq!(w.forge.observation_requests() - before, 2);
    assert_eq!(items(&mut w, quiet), vec![people(21, "new_issue")]);
}

#[test]
fn issue_listings_too_large_for_one_read_are_replaced_by_the_open_listing() {
    let mut w = World::new();
    let enrolled = enroll(&mut w);
    let opened = enrolled + SignedDuration::from_secs(10);
    w.forge
        .put_thread("org/role", thread(1, "ann", "Crash on start", opened));
    w.forge
        .put_thread("org/role", thread(2, "bob", "Docs typo", opened));
    let pass = enrolled + SignedDuration::from_secs(601);
    observe(&mut w, pass);
    assert_eq!(
        items(&mut w, pass),
        vec![people(1, "new_issue"), people(2, "new_issue")]
    );

    // While ArtiDezi is down for some hours, more issues change than one listing reports: a flood
    // of spam is opened and closed, Bob closes his issue and Erin opens one.
    let start = pass + SignedDuration::from_secs(3_600);
    for number in 100..2_101 {
        let at = start + SignedDuration::from_secs(number as i64);
        w.forge.put_thread(
            "org/role",
            ObservedThread {
                open: false,
                closed_at: Some(at),
                updated_at: at,
                ..thread(number, "spammer", "Spam", at)
            },
        );
    }
    w.forge.put_thread(
        "org/role",
        ObservedThread {
            open: false,
            closed_at: Some(start),
            updated_at: start,
            ..thread(2, "bob", "Docs typo", opened)
        },
    );
    w.forge
        .put_thread("org/role", thread(3_000, "erin", "Question", start));

    // Before the daily complete listing is due, the incremental listing is refused once and the
    // open listing replaces it.
    let back = start + SignedDuration::from_secs(12 * 3_600);
    let before = w.forge.observation_requests();
    let errors = observe_reporting(&mut w, back);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].contains("listing every open issue and pull request instead"),
        "{errors:?}"
    );
    // The refused and the open issue listings, and the comments.
    assert_eq!(w.forge.observation_requests() - before, 3);
    assert_eq!(signal(&w, "threads"), SignalStatus::Current);
    assert!(
        signal_detail(&w, "threads").contains("every open one was listed instead"),
        "{}",
        signal_detail(&w, "threads")
    );
    // Bob's issue is missing from one complete listing: not yet closed.
    assert_eq!(
        items(&mut w, back),
        vec![
            people(1, "new_issue"),
            people(2, "new_issue"),
            people(3_000, "new_issue")
        ]
    );

    // The next pass lists every open one again, which confirms the closure.
    let next = back + SignedDuration::from_secs(601);
    let before = w.forge.observation_requests();
    observe(&mut w, next);
    assert_eq!(w.forge.observation_requests() - before, 2);
    assert_eq!(
        items(&mut w, next),
        vec![people(1, "new_issue"), people(3_000, "new_issue")]
    );
    assert_eq!(signal_detail(&w, "threads"), "");

    // Then the incremental listing continues from the open listing: nothing is refused again.
    let quiet = next + SignedDuration::from_secs(601);
    let before = w.forge.observation_requests();
    observe(&mut w, quiet);
    assert_eq!(w.forge.observation_requests() - before, 2);
}

#[test]
fn an_open_listing_too_large_for_one_read_is_not_asked_for_every_pass() {
    let mut w = World::new();
    watch(&mut w);
    let t0 = Timestamp::from_unix_seconds(Timestamp::now().unix_seconds()).unwrap();
    let past = t0 - SignedDuration::from_secs(DAY);
    for number in 1..=2_001 {
        w.forge
            .put_thread("org/role", thread(number, "ann", "Question", past));
    }
    observe(&mut w, t0);
    let first = t0 + SignedDuration::from_secs(120);
    let errors = observe_reporting(&mut w, first);
    assert!(
        errors.len() == 1 && errors[0].contains("too large to observe"),
        "{errors:?}"
    );
    assert_eq!(w.forge.observation_requests(), 1);
    assert_eq!(signal(&w, "threads"), SignalStatus::Failing);

    // It does not shrink by asking often: the next attempt waits for the complete-listing interval.
    for pass in 1..=6 {
        assert!(
            observe_reporting(&mut w, first + SignedDuration::from_secs(pass * 601)).is_empty()
        );
    }
    assert_eq!(w.forge.observation_requests(), 1);
    observe_reporting(&mut w, first + SignedDuration::from_secs(DAY));
    assert_eq!(w.forge.observation_requests(), 2);
}

#[test]
fn edits_after_leaving_draft_do_not_hide_the_replies_before_them() {
    let mut w = World::new();
    let enrolled = enroll(&mut w);
    // A person's draft and a covered Renovate draft, both listed as drafts.
    let opened = enrolled + SignedDuration::from_secs(10);
    let draft = |number, author| ObservedThread {
        draft: true,
        ..pull(number, author, opened)
    };
    w.forge.put_thread("org/role", draft(30, "dave"));
    w.forge.put_thread("org/role", draft(31, "renovate[bot]"));
    let pass = enrolled + SignedDuration::from_secs(601);
    observe(&mut w, pass);
    assert_eq!(items(&mut w, pass), vec![]);
    // Before the next pass both leave draft; Bob answers Dave, Ann asks Renovate's pull request
    // something, and then both titles change.
    let ready = pass + SignedDuration::from_secs(100);
    let replied = ready + SignedDuration::from_secs(100);
    let renamed = replied + SignedDuration::from_secs(100);
    w.forge
        .add_comment("org/role", comment(40, 30, "bob", replied));
    w.forge
        .add_comment("org/role", comment(41, 31, "ann", replied));
    for (number, author) in [(30, "dave"), (31, "renovate[bot]")] {
        w.forge.put_thread(
            "org/role",
            ObservedThread {
                title: "Update dependency to a new major version".into(),
                updated_at: renamed,
                comments: 1,
                ..pull(number, author, opened)
            },
        );
    }
    let next = pass + SignedDuration::from_secs(601);
    observe(&mut w, next);
    // Dave was answered; Ann's request waits.
    assert_eq!(items(&mut w, next), vec![people(31, "bot_comment")]);
}
