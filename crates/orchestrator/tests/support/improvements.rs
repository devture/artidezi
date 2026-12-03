// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Improvement findings: offered by assessments, settled after the verdict, recorded once.

use super::*;
use artidezi_config::model::{
    Improvements, PullRequestAction, PullRequestDiscovery, PullRequestHandler, PullRequestMode,
};
use artidezi_contract::improvements::ImprovementLevel;
use artidezi_forge::NewMergeRequest;

fn enable(w: &mut World, mode: PullRequestMode) {
    let project = w.orchestrator.config.projects.get_mut("roles").unwrap();
    project.pull_requests = Some(PullRequestDiscovery {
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
            mode,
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
    project.improvements = Some(Improvements {
        level: ImprovementLevel::Thorough,
        max_open_fix_prs: 2,
        max_issues_per_review: 3,
        label: "artidezi-improvement".into(),
        report_repositories: vec!["playbook".into()],
        instructions: "Skip vendored files.".into(),
    });
    assert!(artidezi_config::validate(&w.orchestrator.config).is_empty());
}

/// Opens an update and returns its assessment task.
fn assess(w: &mut World) -> Task {
    let repo = w.forge.ensure_repository("org/role").unwrap();
    let main = repo.refname_to_id("refs/heads/main").unwrap();
    let update = seed(
        &repo,
        Some(main),
        "defaults.yml",
        "version: 2.0.0\n",
        "Update",
    );
    repo.reference("refs/heads/main", main, true, "restore target")
        .unwrap();
    repo.reference("refs/heads/renovate/update", update, true, "update")
        .unwrap();
    w.forge
        .open_merge_request_as(
            "org/role",
            "renovate[bot]",
            &NewMergeRequest {
                title: "Update dependency".into(),
                body: "An upstream update".into(),
                source_branch: "renovate/update".into(),
                target_branch: "main".into(),
                draft: false,
            },
        )
        .unwrap();
    let report = w
        .orchestrator
        .scan_pull_requests(Some("roles"), true)
        .unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    w.orchestrator.db.get_task(&report.queued[0]).unwrap()
}

const FINDINGS: &str = r#"{"schema_version": 1, "improvements": [
 {"kind": "new", "repository": "role", "title": "Drop the ignored legacy option",
  "what": "The option has no effect since 2.0.", "why": "It misleads readers.",
  "where": [{"path": "defaults.yml", "anchor": "legacy_option", "line": 3}],
  "suggested_fix": "Remove it.", "evidence": [{"kind": "changelog", "source": "CHANGELOG.md"}]},
 {"kind": "new", "repository": "playbook", "title": "Stop passing the legacy option",
  "what": "The playbook sets it.", "why": "It has no effect.",
  "where": [{"path": "README.md", "anchor": "Configuration"}], "suggested_fix": "Remove it."}]}"#;

fn agent(w: &World, outcome: &str, findings: Option<&str>) -> PathBuf {
    let questions = if outcome == "needs_human" {
        r#","questions_for_human":["Which version?"]"#
    } else {
        ""
    };
    let mut body = format!(
        "test -n \"$ARTIDEZI_IMPROVEMENTS_PATH\"\n\
         cat > \"$ARTIDEZI_RESULT_PATH\" <<'JSON'\n\
         {{\"schema_version\":1,\"outcome\":\"{outcome}\",\"summary\":\"Assessed.\",\"repositories\":[{{\"id\":\"role\",\"changed\":false}}]{questions}}}\n\
         JSON\n"
    );
    if let Some(findings) = findings {
        body.push_str(&format!(
            "cat > \"$ARTIDEZI_IMPROVEMENTS_PATH\" <<'JSON'\n{findings}\nJSON\n"
        ));
    }
    w.script(&format!("{outcome}.sh"), &body)
}

fn findings_of(w: &World, task: &Task) -> ImprovementFindings {
    let attempt = w.orchestrator.db.latest_attempt(&task.id).unwrap().unwrap();
    w.orchestrator
        .db
        .improvement_findings(&attempt.id)
        .unwrap()
        .expect("findings row")
}

fn event_kinds(w: &World, task: &Task) -> Vec<String> {
    w.orchestrator
        .db
        .list_events(&task.id)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect()
}

#[test]
fn findings_are_recorded_once_each_after_the_verdict() {
    let mut w = World::new();
    enable(&mut w, PullRequestMode::Publish);
    let task = assess(&mut w);
    let attempt = w.orchestrator.db.latest_attempt(&task.id).unwrap().unwrap();
    let section = w
        .orchestrator
        .load_job(&attempt)
        .unwrap()
        .improvements
        .unwrap();
    assert_eq!(section.level, ImprovementLevel::Thorough);
    assert_eq!(section.max_issues, 3);
    assert_eq!(section.instructions, "Skip vendored files.");
    assert_eq!(section.repositories, vec!["playbook".into(), "role".into()]);
    assert!(section.snapshot.is_none());

    let script = agent(&w, "approve_untouched", Some(FINDINGS));
    assert_eq!(w.work(&script), AttemptState::Valid);
    // The verdict is delivered as without the feature; processing happens apart from it.
    assert_eq!(
        w.orchestrator.db.get_task(&task.id).unwrap().state,
        TaskState::Done
    );
    assert_eq!(findings_of(&w, &task).state, FindingsState::Pending);
    assert!(
        w.orchestrator
            .db
            .list_improvement_issues(&task.id)
            .unwrap()
            .is_empty()
    );

    let report = w.orchestrator.tick().unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(findings_of(&w, &task).state, FindingsState::Processed);
    let issues = w.orchestrator.db.list_improvement_issues(&task.id).unwrap();
    assert_eq!(issues.len(), 2);
    assert_eq!(issues[0].finding_id, format!("{}:0", attempt.id));
    assert_eq!(issues[0].kind, ImprovementIssueKind::Fix);
    assert_eq!(issues[0].remote, "org/role");
    assert_eq!(
        issues[0].title.as_deref(),
        Some("Drop the ignored legacy option")
    );
    assert_eq!(issues[1].finding_id, format!("{}:1", attempt.id));
    assert_eq!(issues[1].kind, ImprovementIssueKind::ReportOnly);
    assert!(
        issues
            .iter()
            .all(|i| i.state == ImprovementIssueState::Pending && i.issue_number.is_none())
    );
    assert!(event_kinds(&w, &task).contains(&"improvement.findings_processed".to_owned()));

    // Another pass finds nothing left to do.
    w.orchestrator.tick().unwrap();
    assert_eq!(
        w.orchestrator
            .db
            .list_improvement_issues(&task.id)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn dry_run_findings_would_open_and_absent_findings_are_missing() {
    let mut w = World::new();
    enable(&mut w, PullRequestMode::DryRun);
    let task = assess(&mut w);
    let script = agent(&w, "approve_untouched", Some(FINDINGS));
    assert_eq!(w.work(&script), AttemptState::Valid);
    w.orchestrator.tick().unwrap();
    let issues = w.orchestrator.db.list_improvement_issues(&task.id).unwrap();
    assert_eq!(issues.len(), 2);
    assert!(
        issues
            .iter()
            .all(|i| i.state == ImprovementIssueState::WouldOpen)
    );

    let mut w = World::new();
    enable(&mut w, PullRequestMode::DryRun);
    let task = assess(&mut w);
    let script = agent(&w, "approve_untouched", None);
    assert_eq!(w.work(&script), AttemptState::Valid);
    let findings = findings_of(&w, &task);
    assert_eq!(findings.state, FindingsState::Missing);
    assert!(findings.document.is_none());
    assert!(event_kinds(&w, &task).contains(&"improvement.findings_missing".to_owned()));
    w.orchestrator.tick().unwrap();
    assert_eq!(findings_of(&w, &task).state, FindingsState::Missing);
}

#[test]
fn invalid_documents_are_rejected_whole_without_touching_the_verdict() {
    let covered = r#"{"schema_version": 1, "improvements": [
     {"kind": "covered", "repository": "role", "issue": 9, "new_evidence": "Still there."}]}"#;
    let runaway = format!(
        r#"{{"schema_version": 1, "improvements": [{}]}}"#,
        [r#"{"kind": "covered", "repository": "role", "issue": 9}"#; 4].join(",")
    );
    let elsewhere = FINDINGS.replace("\"playbook\"", "\"elsewhere\"");
    for (document, reason) in [
        (covered, "not in the snapshot"),
        (runaway.as_str(), "above the limit of 3"),
        (elsewhere.as_str(), "may not receive issues"),
        ("not json", "not valid"),
    ] {
        let mut w = World::new();
        enable(&mut w, PullRequestMode::DryRun);
        let task = assess(&mut w);
        let script = agent(&w, "approve_untouched", Some(document));
        assert_eq!(w.work(&script), AttemptState::Valid);
        assert_eq!(
            w.orchestrator.db.get_task(&task.id).unwrap().state,
            TaskState::Done
        );
        w.orchestrator.tick().unwrap();
        let findings = findings_of(&w, &task);
        assert_eq!(findings.state, FindingsState::Rejected, "{reason}");
        assert!(
            findings.reason.as_deref().unwrap().contains(reason),
            "{:?}",
            findings.reason
        );
        assert!(event_kinds(&w, &task).contains(&"improvement.findings_rejected".to_owned()));
        assert!(
            w.orchestrator
                .db
                .list_improvement_issues(&task.id)
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn outcomes_without_a_verdict_ignore_findings_and_manual_tasks_offer_none() {
    let mut w = World::new();
    enable(&mut w, PullRequestMode::DryRun);
    let task = assess(&mut w);
    let script = agent(&w, "needs_human", Some(FINDINGS));
    assert_eq!(w.work(&script), AttemptState::Valid);
    w.orchestrator.tick().unwrap();
    let findings = findings_of(&w, &task);
    assert_eq!(findings.state, FindingsState::Ignored);
    assert!(findings.reason.unwrap().contains("needs_human"));
    assert!(
        w.orchestrator
            .db
            .list_improvement_issues(&task.id)
            .unwrap()
            .is_empty()
    );

    let manual = w
        .orchestrator
        .create_manual_task("roles", "Inspect", "operator", &TaskSelection::default())
        .unwrap();
    let attempt = w
        .orchestrator
        .db
        .latest_attempt(&manual.id)
        .unwrap()
        .unwrap();
    assert!(
        w.orchestrator
            .load_job(&attempt)
            .unwrap()
            .improvements
            .is_none()
    );
}
