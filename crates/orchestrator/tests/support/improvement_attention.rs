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
    // It is read on the forge.
    assert!(item.details.forge_issue);
    assert!(
        item.link("https://artidezi.example")
            .ends_with(&format!("org/playbook/issues/{number}"))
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
    assert_eq!(found[0].details.task_number, Some(fix.number));
    assert_eq!(
        found[0].details.untrusted_title,
        format!("Fix #{number}: Drop the ignored legacy option")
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
