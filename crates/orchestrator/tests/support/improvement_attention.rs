// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! The attention items of improvement issues and their fixes: decisions only, derived from
//! stored state.

use super::improvement_fixes::{published_fix, reported};
use super::improvements::{FINDINGS, agent, assess, enable, later, pass, rows};
use super::*;
use artidezi_config::model::PullRequestMode;

/// The open items of improvements and fix tasks, after a projection at `at`.
fn items(w: &mut World, at: Timestamp) -> Vec<AttentionItem> {
    w.orchestrator.project_attention_at(at).unwrap();
    let fixes: Vec<String> = w
        .orchestrator
        .db
        .list_tasks(None)
        .unwrap()
        .into_iter()
        .filter(|task| task.kind == TaskKind::Improvement)
        .map(|task| format!("task:{}", task.id))
        .collect();
    w.orchestrator
        .db
        .list_attention_items()
        .unwrap()
        .into_iter()
        .filter(|item| {
            item.resolved_at.is_none()
                && (item.subject.starts_with("improvement:")
                    || item.subject.starts_with("findings:")
                    || fixes.contains(&item.subject))
        })
        .collect()
}

fn summary(items: &[AttentionItem]) -> Vec<(String, AttentionKind, &'static str)> {
    let mut summary: Vec<_> = items
        .iter()
        .map(|item| (item.subject.clone(), item.kind, item.needed()))
        .collect();
    summary.sort();
    summary
}

#[test]
fn report_only_issues_are_decisions_and_new_fix_issues_notify_nobody() {
    let mut w = World::new();
    let task = reported(&mut w, FINDINGS);
    let issues = rows(&w, &task);
    let report_only = &issues[1];
    assert_eq!(report_only.kind, ImprovementIssueKind::ReportOnly);
    let found = items(&mut w, later(1));
    assert_eq!(
        summary(&found),
        [(
            format!("improvement:{}", report_only.finding_id),
            AttentionKind::Decision,
            "Report only"
        )]
    );
    let item = &found[0];
    assert_eq!(item.project.as_deref(), Some("roles"));
    let number = report_only.issue_number.unwrap();
    assert_eq!(item.details.label, format!("org/playbook #{number}"));
    assert_eq!(
        item.details.untrusted_title,
        "Stop passing the legacy option"
    );
    // Like an incoming change, it links to its row in ArtiDezi, which links the issue.
    assert!(!item.links_to_forge());
    assert_eq!(
        item.link("https://artidezi.example"),
        format!(
            "https://artidezi.example/improvements?project=roles&filter=&q=org%2Fplaybook%20%23{number}&page=1#finding-{}",
            artidezi_store::model::percent_encode(&report_only.finding_id)
        )
    );
}

#[test]
fn fix_prs_wait_for_review_and_a_declined_fix_needs_attention() {
    let mut w = World::new();
    let (task, fix, mr, number) = published_fix(&mut w);
    let found = items(&mut w, later(15));
    assert_eq!(
        summary(&found),
        [(
            format!("task:{}", fix.id),
            AttentionKind::Decision,
            "Fix ready for review"
        )]
    );
    // Named by its issue, linked to the fix task.
    assert_eq!(found[0].details.task_number, Some(fix.number));
    assert_eq!(found[0].details.label, format!("org/role #{number}"));
    assert_eq!(
        found[0].details.untrusted_title,
        "Drop the ignored legacy option"
    );

    // A person closes the fix PR: the review item resolves and the row needs a person.
    w.forge.close_as_person("org/role", mr.number);
    let report = pass(&mut w.orchestrator, later(20));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let row = rows(&w, &task)[0].clone();
    assert!(row.declined);
    let found = items(&mut w, later(21));
    assert_eq!(
        summary(&found),
        [(
            format!("improvement:{}", row.finding_id),
            AttentionKind::Decision,
            "Fix needs attention"
        )]
    );
    // It links to the fix task, where the fix ended.
    assert_eq!(found[0].details.task_number, Some(fix.number));
    assert!(!found[0].details.forge_issue);

    // Trying again resolves it.
    w.orchestrator
        .try_fix_again(&row.finding_id, "admin")
        .unwrap();
    assert!(items(&mut w, later(22)).is_empty());
}

#[test]
fn refused_writes_and_rejected_findings_need_attention_for_a_while() {
    let mut w = World::new();
    enable(&mut w, PullRequestMode::Publish);
    // No issue writes are granted: both rows are refused.
    let task = assess(&mut w);
    let script = agent(&w, "approve_untouched", Some(FINDINGS));
    assert_eq!(w.work(&script), AttemptState::Valid);
    pass(&mut w.orchestrator, Timestamp::now());
    let issues = rows(&w, &task);
    assert!(
        issues
            .iter()
            .all(|row| row.state == ImprovementIssueState::Refused)
    );
    let found = items(&mut w, later(1));
    assert_eq!(
        summary(&found),
        issues
            .iter()
            .map(|row| (
                format!("improvement:{}", row.finding_id),
                AttentionKind::Decision,
                "Fix needs attention"
            ))
            .collect::<Vec<_>>()
    );
    assert!(
        found
            .iter()
            .all(|item| item.details.task_number == Some(task.number))
    );
    assert_eq!(found[0].details.label, "org/role · improvement");

    // A findings document dropped as a whole is a notice on its assessment.
    let rejected = assess_branch_rejected(&mut w);
    let found = items(&mut w, later(2));
    let notice = found
        .iter()
        .find(|item| item.subject.starts_with("findings:"))
        .expect("an item for the rejected findings");
    assert_eq!(notice.needed(), "Fix needs attention");
    assert_eq!(notice.details.task_number, Some(rejected.number));
    assert!(notice.details.untrusted_title.contains("not valid"));

    // Nothing is left to act on: the items resolve after two weeks.
    assert!(items(&mut w, later(15 * 24 * 60)).is_empty());
}

/// Another update whose findings document is invalid.
fn assess_branch_rejected(w: &mut World) -> Task {
    let task = super::improvements::assess_branch(w, "renovate/other");
    let script = agent(
        w,
        "approve_untouched",
        Some(r#"{"schema_version": 1, "improvements": [{"kind": "new"}]}"#),
    );
    assert_eq!(w.work(&script), AttemptState::Valid);
    pass(&mut w.orchestrator, Timestamp::now());
    assert_eq!(
        w.orchestrator
            .db
            .task_improvement_findings(&task.id)
            .unwrap()[0]
            .state,
        FindingsState::Rejected
    );
    task
}

/// The fake forge's listing of an issue ArtiDezi opened, which its issue store does not feed.
fn listed_issue(number: u64, created: Timestamp) -> artidezi_forge::ObservedThread {
    artidezi_forge::ObservedThread {
        number,
        pull_request: false,
        title: "Drop the ignored legacy option".into(),
        body: String::new(),
        author: artidezi_forge::Actor {
            login: artidezi_forge::fake::BOT_LOGIN.into(),
            bot: true,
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

fn reply(id: u64, number: u64, login: &str, at: Timestamp) -> artidezi_forge::ObservedComment {
    artidezi_forge::ObservedComment {
        id,
        number,
        author: artidezi_forge::Actor {
            login: login.into(),
            bot: false,
        },
        created_at: at,
        updated_at: at,
    }
}

fn observe(w: &mut World, at: Timestamp) {
    let errors = w.orchestrator.observe_repositories_at(at).unwrap();
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn replies_on_improvement_issues_are_observed_like_replies_on_bot_pull_requests() {
    let mut w = World::new();
    let task = reported(&mut w, FINDINGS);
    let number = rows(&w, &task)[0].issue_number.unwrap();
    let t0 = Timestamp::from_unix_seconds(Timestamp::now().unix_seconds()).unwrap();
    w.forge.put_thread("org/role", listed_issue(number, t0));
    // ArtiDezi's other issues stay silent.
    w.forge.put_thread("org/role", listed_issue(900, t0));
    observe(&mut w, t0);
    let enrolled = t0 + SignedDuration::from_secs(120);
    observe(&mut w, enrolled);
    let thread = |w: &World, number: u64| {
        w.orchestrator
            .db
            .list_observed_threads(None)
            .unwrap()
            .into_iter()
            .find(|thread| thread.number == number)
            .unwrap()
    };
    assert!(thread(&w, number).history_known);

    // Recording the row again, as a recovered creation would, has its history read again.
    {
        let row = &rows(&w, &task)[0];
        let change = ImprovementIssueChange {
            state: ImprovementIssueState::Open,
            issue: Some((number, row.issue_url.clone().unwrap())),
            retry_count: None,
            next_attempt_at: None,
            event: "improvement.issue_opened".into(),
            payload: serde_json::json!({"issue": number}),
        };
        assert!(
            w.orchestrator
                .db
                .change_improvement_issue(
                    &row.finding_id,
                    ImprovementIssueState::Open,
                    &change,
                    enrolled
                )
                .unwrap()
        );
    }
    assert!(thread(&w, number).history_due);

    // A person replies: it needs an answer, labelled for improvement issues.
    for (id, on) in [(1, number), (2, 900)] {
        w.forge.add_comment(
            "org/role",
            reply(id, on, "ann", enrolled + SignedDuration::from_secs(60)),
        );
    }
    let next = enrolled + SignedDuration::from_secs(700);
    observe(&mut w, next);
    assert!(!thread(&w, number).history_due);
    let subject = format!("people:roles/role#{number}");
    let people = |w: &mut World, at: Timestamp| -> Vec<AttentionItem> {
        w.orchestrator.project_attention_at(at).unwrap();
        w.orchestrator
            .db
            .list_attention_items()
            .unwrap()
            .into_iter()
            .filter(|item| item.resolved_at.is_none() && item.subject.starts_with("people:"))
            .collect()
    };
    let found = people(&mut w, next);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].subject, subject);
    assert_eq!(found[0].reason, "bot_comment");
    assert_eq!(found[0].needed(), "Reply on improvement issue");
    assert!(found[0].details.forge_issue);

    // Someone else answers.
    w.forge.add_comment(
        "org/role",
        reply(3, number, "bob", next + SignedDuration::from_secs(60)),
    );
    let last = next + SignedDuration::from_secs(700);
    observe(&mut w, last);
    assert!(people(&mut w, last).is_empty());
}

#[test]
fn replies_count_as_on_improvement_issues_only_on_their_instance() {
    let mut w = World::new();
    let task = reported(&mut w, FINDINGS);
    let number = rows(&w, &task)[0].issue_number.unwrap();
    let t0 = Timestamp::from_unix_seconds(Timestamp::now().unix_seconds()).unwrap();
    w.forge.put_thread("org/role", listed_issue(number, t0));
    observe(&mut w, t0);
    let enrolled = t0 + SignedDuration::from_secs(120);
    observe(&mut w, enrolled);
    w.forge.add_comment(
        "org/role",
        reply(1, number, "ann", enrolled + SignedDuration::from_secs(60)),
    );
    let next = enrolled + SignedDuration::from_secs(700);
    observe(&mut w, next);
    let replies = |w: &mut World| -> usize {
        w.orchestrator.project_attention_at(next).unwrap();
        w.orchestrator
            .db
            .list_attention_items()
            .unwrap()
            .into_iter()
            .filter(|item| item.resolved_at.is_none() && item.subject.starts_with("people:"))
            .count()
    };
    assert_eq!(replies(&mut w), 1);
    // On another instance the row's number names another issue, here one by a bot.
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    let repoint = |w: &mut World, url: &str| {
        w.orchestrator
            .config
            .forges
            .get_mut("fake")
            .unwrap()
            .api_base_url = url.into();
    };
    repoint(&mut w, "https://forge.example.org/api/v1");
    assert_eq!(replies(&mut w), 0);
    repoint(&mut w, &original);
    assert_eq!(replies(&mut w), 1);
}
