// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Fixing improvement issues: the settled-delivery gate, admission in batches, fix PRs, closing
//! and retiring.

use super::improvements::{
    agent, assess, enable, events_of, grant, issues_titled, later, pass, rows,
};
use super::*;
use artidezi_config::model::PullRequestMode;
use artidezi_contract::common::RepositoryAccess;
use artidezi_forge::{MergeMethod, MergeRequestState as RemoteState};

/// Two findings in the role, which ArtiDezi fixes.
pub(crate) const FIX_FINDINGS: &str = r#"{"schema_version": 1, "improvements": [
 {"kind": "new", "repository": "role", "title": "Drop the ignored legacy option",
  "what": "The option has no effect since 2.0.", "why": "It misleads readers.",
  "where": [{"path": "defaults.yml", "anchor": "legacy_option", "line": 3}],
  "suggested_fix": "Remove it.", "evidence": [{"kind": "changelog", "source": "CHANGELOG.md"}]},
 {"kind": "new", "repository": "role", "title": "Rename the deprecated setting",
  "what": "The setting was renamed in 2.0.", "why": "The old name goes away in 3.0.",
  "where": [{"path": "defaults.yml", "anchor": "version"}], "suggested_fix": "Rename it."}]}"#;

/// The source pull request of an assessment, as the forge has it.
pub(crate) fn source_pull(w: &World, task: &Task) -> artidezi_forge::MergeRequestInfo {
    let policy: artidezi_config::ResolvedProjectPolicy =
        serde_json::from_str(&task.policy_snapshot).unwrap();
    let source = policy.source_pull_request.unwrap();
    w.forge
        .get_merge_request("org/role", source.number)
        .unwrap()
}

/// An approved update whose findings are open issues; the update itself is still open.
pub(crate) fn reported(w: &mut World, findings: &str) -> Task {
    enable(w, PullRequestMode::Publish);
    grant(w);
    let task = assess(w);
    let script = agent(w, "approve_untouched", Some(findings));
    assert_eq!(w.work(&script), AttemptState::Valid);
    let report = pass(&mut w.orchestrator, Timestamp::now());
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(
        rows(w, &task)
            .iter()
            .all(|row| row.state == ImprovementIssueState::Open)
    );
    task
}

fn gates(w: &World, task: &Task) -> Vec<Option<FixGate>> {
    rows(w, task).into_iter().map(|row| row.gate).collect()
}

/// Merges a pull request as a person would.
pub(crate) fn merge_as_person(w: &World, remote: &str, number: u64) {
    let head = w
        .forge
        .get_merge_request(remote, number)
        .unwrap()
        .head_commit;
    w.forge
        .merge(remote, number, &head, MergeMethod::Merge)
        .unwrap();
}

#[test]
fn fixes_wait_until_the_assessed_change_landed() {
    let mut w = World::new();
    let task = reported(&mut w, FIX_FINDINGS);
    assert_eq!(gates(&w, &task), vec![None, None]);
    // The approved update is still open: nothing landed yet.
    let report = pass(&mut w.orchestrator, later(5));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(gates(&w, &task), vec![None, None]);

    // A failed read leaves the gate unsettled.
    let source = source_pull(&w, &task);
    merge_as_person(&w, "org/role", source.number);
    w.forge.rate_limit_next_issue_request(Timestamp::now());
    let report = pass(&mut w.orchestrator, later(10));
    assert!(
        report.errors.iter().any(|e| e.contains("delivery of")),
        "{:?}",
        report.errors
    );
    assert_eq!(gates(&w, &task), vec![None, None]);

    let report = pass(&mut w.orchestrator, later(20));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(
        gates(&w, &task),
        vec![Some(FixGate::Landed), Some(FixGate::Landed)]
    );
    let rows = rows(&w, &task);
    assert!(rows[0].fix_queued_at.is_some());
    assert_eq!(rows[0].fix_queued_at, rows[1].fix_queued_at);
    let settled = events_of(&w, &task, "improvement.delivery_settled");
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].payload["source"], "merged");
    assert_eq!(settled[0].payload["rows"], 2);
}

#[test]
fn a_change_closed_unmerged_settles_as_not_landed() {
    let mut w = World::new();
    let task = reported(&mut w, FIX_FINDINGS);
    let source = source_pull(&w, &task);
    w.forge.close_as_person("org/role", source.number);
    let report = pass(&mut w.orchestrator, later(5));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(
        gates(&w, &task),
        vec![Some(FixGate::NotLanded), Some(FixGate::NotLanded)]
    );
}

/// An agent that adapts the update in both repositories and reports the findings.
fn adapting_agent(w: &World, findings: &str) -> PathBuf {
    let mut body = String::new();
    for repository in ["role", "playbook"] {
        body.push_str(&format!(
            "cd \"$ARTIDEZI_WORKSPACE/repos/{repository}\"\n\
             echo adapted >> CHANGES.md\n\
             git add CHANGES.md\n\
             git commit -q -m \"Adapt {repository}\"\n\
             {repository}=$(git rev-parse HEAD)\n"
        ));
    }
    body.push_str(&format!(
        "cat > \"$ARTIDEZI_RESULT_PATH\" <<JSON\n\
         {{\"schema_version\":1,\"outcome\":\"proposal\",\"summary\":\"Adapted.\",\"repositories\":[\
         {{\"id\":\"role\",\"changed\":true,\"head_commit\":\"$role\"}},\
         {{\"id\":\"playbook\",\"changed\":true,\"head_commit\":\"$playbook\"}}]}}\n\
         JSON\n\
         cat > \"$ARTIDEZI_IMPROVEMENTS_PATH\" <<'JSON'\n{findings}\nJSON\n"
    ));
    w.script("adapt.sh", &body)
}

#[test]
fn adaptations_in_several_repositories_settle_once_none_is_open() {
    let mut w = World::new();
    enable(&mut w, PullRequestMode::Publish);
    grant(&w);
    let project = w.orchestrator.config.projects.get_mut("roles").unwrap();
    project
        .repositories
        .get_mut("playbook")
        .unwrap()
        .agent_access = RepositoryAccess::ReadWrite;
    project.improvements.as_mut().unwrap().report_repositories = vec![];
    let task = assess(&mut w);
    let script = adapting_agent(&w, FIX_FINDINGS);
    assert_eq!(w.work(&script), AttemptState::Valid);
    let report = pass(&mut w.orchestrator, Timestamp::now());
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let proposals = w.orchestrator.db.list_merge_requests(&task.id).unwrap();
    assert_eq!(proposals.len(), 2);
    assert!(
        rows(&w, &task)
            .iter()
            .all(|row| row.state == ImprovementIssueState::Open)
    );

    // One adaptation merged, the other is still open.
    let playbook = proposals
        .iter()
        .find(|mr| mr.repository_id == "playbook")
        .unwrap();
    merge_as_person(&w, "org/playbook", playbook.number);
    pass(&mut w.orchestrator, later(5));
    assert_eq!(gates(&w, &task), vec![None, None]);

    // Once the other is closed, the merged one has landed.
    let role = proposals
        .iter()
        .find(|mr| mr.repository_id == "role")
        .unwrap();
    w.forge.close_as_person("org/role", role.number);
    assert_eq!(
        w.forge
            .get_merge_request("org/role", role.number)
            .unwrap()
            .state,
        RemoteState::Closed
    );
    pass(&mut w.orchestrator, later(10));
    assert_eq!(
        gates(&w, &task),
        vec![Some(FixGate::Landed), Some(FixGate::Landed)]
    );
    let settled = &events_of(&w, &task, "improvement.delivery_settled")[0];
    assert_eq!(settled.payload["source"], "open");
    assert!(issues_titled(&w, "org/role", "Drop the ignored legacy option").len() == 1);
}
