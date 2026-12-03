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

/// Three findings in the role.
pub(crate) const THREE_FINDINGS: &str = r#"{"schema_version": 1, "improvements": [
 {"kind": "new", "repository": "role", "title": "Drop the ignored legacy option",
  "what": "The option has no effect since 2.0.", "why": "It misleads readers.",
  "where": [{"path": "defaults.yml", "anchor": "legacy_option", "line": 3}],
  "suggested_fix": "Remove it.", "evidence": [{"kind": "changelog", "source": "CHANGELOG.md"}]},
 {"kind": "new", "repository": "role", "title": "Rename the deprecated setting",
  "what": "The setting was renamed in 2.0.", "why": "The old name goes away in 3.0.",
  "where": [{"path": "defaults.yml", "anchor": "version"}], "suggested_fix": "Rename it."},
 {"kind": "new", "repository": "role", "title": "Correct the stale comment",
  "what": "The comment names 1.x.", "why": "It is wrong.",
  "where": [{"path": "README.md", "anchor": "Usage"}], "suggested_fix": "Update it."}]}"#;

/// Reported findings whose change landed; the next maintenance pass admits fix tasks.
pub(crate) fn landed(w: &mut World, findings: &str) -> Task {
    let task = reported(w, findings);
    let source = source_pull(w, &task);
    merge_as_person(w, "org/role", source.number);
    let report = pass(&mut w.orchestrator, later(5));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(rows(w, &task).iter().all(|row| row.gate.is_some()));
    task
}

/// The fix tasks of an assessment's rows, in finding order.
pub(crate) fn fix_tasks(w: &World, task: &Task) -> Vec<Option<Task>> {
    rows(w, task)
        .into_iter()
        .map(|row| {
            row.fix_task_id
                .map(|id| w.orchestrator.db.get_task(&id).unwrap())
        })
        .collect()
}

/// A fix that changes the role.
pub(crate) fn fix_agent(w: &World, name: &str) -> PathBuf {
    w.script(
        name,
        "cd \"$ARTIDEZI_WORKSPACE/repos/role\"\n\
         echo \"fix by $ARTIDEZI_ATTEMPT_ID\" >> CHANGES.md\n\
         git add CHANGES.md\n\
         git commit -q -m \"Fix by $ARTIDEZI_ATTEMPT_ID\"\n\
         head=$(git rev-parse HEAD)\n\
         cat > \"$ARTIDEZI_RESULT_PATH\" <<JSON\n\
         {\"schema_version\":1,\"outcome\":\"proposal\",\"summary\":\"Removed the option.\",\"evidence\":[{\"kind\":\"local_check\",\"source\":\"grep\",\"note\":\"No use left.\"}],\"repositories\":[{\"id\":\"role\",\"changed\":true,\"head_commit\":\"$head\"}]}\n\
         JSON\n",
    )
}

/// A fix that finds nothing to change.
pub(crate) fn unchanged_agent(w: &World, outcome: &str) -> PathBuf {
    let questions = if outcome == "needs_human" {
        r#","questions_for_human":["Which one?"]"#
    } else {
        ""
    };
    w.script(
        &format!("fix-{outcome}.sh"),
        &format!(
            "cat > \"$ARTIDEZI_RESULT_PATH\" <<'JSON'\n\
             {{\"schema_version\":1,\"outcome\":\"{outcome}\",\"summary\":\"The option is already gone.\",\"repositories\":[{{\"id\":\"role\",\"changed\":false}}]{questions}}}\n\
             JSON\n"
        ),
    )
}

/// Works the next queued attempt and returns its task.
pub(crate) fn work_fix(w: &mut World, script: &Path) -> Task {
    let queued = w
        .orchestrator
        .db
        .list_tasks(Some(TaskState::Working))
        .unwrap();
    assert!(!queued.is_empty());
    assert_eq!(w.work(script), AttemptState::Valid);
    let attempt = w
        .orchestrator
        .db
        .list_tasks(None)
        .unwrap()
        .into_iter()
        .filter_map(|task| w.orchestrator.db.latest_attempt(&task.id).unwrap())
        .max_by_key(|attempt| attempt.updated_at)
        .unwrap();
    w.orchestrator.db.get_task(&attempt.task_id).unwrap()
}

#[test]
fn oversized_batches_start_only_when_no_slot_is_taken_and_later_batches_wait() {
    let mut w = World::new();
    let first = landed(&mut w, THREE_FINDINGS);
    // Admission happens in the maintenance pass after the gate settled.
    let report = pass(&mut w.orchestrator, later(10));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    // Three rows, two slots, none taken: the two oldest start, the third waits.
    let tasks = fix_tasks(&w, &first);
    assert!(tasks[0].is_some() && tasks[1].is_some() && tasks[2].is_none());
    assert!(
        tasks
            .iter()
            .flatten()
            .all(|task| task.kind == TaskKind::Improvement && task.state == TaskState::Working)
    );
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 2);
    let admitted = events_of(&w, &first, "fix.admitted");
    assert_eq!(admitted.len(), 2);

    // A fix PR whose task a person closed keeps its slot.
    let published = {
        let script = fix_agent(&w, "fix-1.sh");
        work_fix(&mut w, &script)
    };
    assert_eq!(published.state, TaskState::AwaitingReview);
    w.orchestrator
        .close_task(&published.id, "operator")
        .unwrap();
    // A fix that asked a person keeps its slot too.
    let asked = {
        let script = unchanged_agent(&w, "needs_human");
        work_fix(&mut w, &script)
    };
    assert_eq!(asked.state, TaskState::NeedsHuman);
    pass(&mut w.orchestrator, later(20));
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 2);
    assert!(fix_tasks(&w, &first)[2].is_none());

    // Closing the question frees one slot; the rest of the batch starts in it.
    w.orchestrator.close_task(&asked.id, "operator").unwrap();
    pass(&mut w.orchestrator, later(30));
    assert!(fix_tasks(&w, &first)[2].is_some());
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 2);

    // The open fix PR is closed: its slot is free again.
    let mr = &w
        .orchestrator
        .db
        .list_merge_requests(&published.id)
        .unwrap()[0];
    w.forge.close_as_person("org/role", mr.number);
    pass(&mut w.orchestrator, later(40));
    assert!(w.orchestrator.db.fix_slots_taken("roles").unwrap() <= 2);
}

#[test]
fn fix_tasks_fix_one_issue_and_publish_a_pr_that_closes_it() {
    let mut w = World::new();
    let task = landed(&mut w, FIX_FINDINGS);
    let row = &rows(&w, &task)[0];
    let number = row.issue_number.unwrap();
    // A comment on the issue reaches the fix as data.
    w.forge
        .comment_on_issue("org/role", number, "Also check the docs.")
        .unwrap();
    pass(&mut w.orchestrator, later(10));
    let fix = fix_tasks(&w, &task)[0].clone().unwrap();
    let policy: artidezi_config::ResolvedProjectPolicy =
        serde_json::from_str(&fix.policy_snapshot).unwrap();
    assert_eq!(policy.delivery_mode, DeliveryMode::MergeRequest);
    assert!(!policy.effects.merge_source_merge_request_on_safe_verdict);
    assert!(!policy.effects.merge_adaptation_merge_requests);
    assert_eq!(
        policy.repositories["role"].access,
        RepositoryAccess::ReadWrite
    );
    assert_eq!(
        policy.repositories["playbook"].access,
        RepositoryAccess::ReadOnly
    );
    assert!(policy.repositories.values().all(|r| r.tagging.is_none()));
    let frozen = policy.improvement_fix.as_ref().unwrap();
    assert_eq!(frozen.issue_number, number);
    assert_eq!(frozen.finding_id, row.finding_id);
    assert!(frozen.landed);

    let attempt = w.orchestrator.db.latest_attempt(&fix.id).unwrap().unwrap();
    let job = w.orchestrator.load_job(&attempt).unwrap();
    assert_eq!(job.prompt_template_version, 18);
    assert!(job.improvements.is_none());
    let prompt =
        String::from_utf8(w.orchestrator.artifacts.get(&job.task_document).unwrap()).unwrap();
    assert!(prompt.contains(&format!(
        "This task fixes one improvement issue that ArtiDezi opened: #{number} in `role`"
    )));
    assert!(prompt.contains("which here means that the issue no longer applies"));
    assert!(!prompt.contains("did not land"));
    assert!(prompt.contains("What:\nThe option has no effect since 2.0."));
    assert!(prompt.contains("- defaults.yml:3: legacy_option"));
    assert!(prompt.contains("Also check the docs."));
    assert!(prompt.contains(&row.finding_id));

    let fixed = {
        let script = fix_agent(&w, "fix.sh");
        work_fix(&mut w, &script)
    };
    assert_eq!(fixed.state, TaskState::AwaitingReview);
    let mr = &w.orchestrator.db.list_merge_requests(&fixed.id).unwrap()[0];
    assert_eq!(mr.source_branch, format!("artidezi/{}", fixed.id));
    let pull = w.forge.get_merge_request("org/role", mr.number).unwrap();
    assert_eq!(
        pull.title,
        format!("Fix #{number}: Drop the ignored legacy option")
    );
    assert!(
        pull.body
            .starts_with(&format!("Fixes #{number}.\n\nRemoved the option.\n\n")),
        "{}",
        pull.body
    );
    assert!(
        pull.body
            .contains("<details>\n<summary>Evidence (1 item)</summary>")
    );
    assert!(pull.body.contains("Human review and merge are required."));
}

#[test]
fn a_closed_issue_stops_publication_of_its_fix() {
    let mut w = World::new();
    let task = landed(&mut w, FIX_FINDINGS);
    pass(&mut w.orchestrator, later(10));
    let row = rows(&w, &task)[0].clone();
    let fix = fix_tasks(&w, &task)[0].clone().unwrap();
    w.forge
        .close_issue("org/role", row.issue_number.unwrap())
        .unwrap();
    // The first queued attempt is this row's.
    let worked = {
        let script = fix_agent(&w, "fix.sh");
        work_fix(&mut w, &script)
    };
    assert_eq!(worked.id, fix.id);
    assert_eq!(worked.state, TaskState::Closed);
    assert!(
        w.orchestrator
            .db
            .list_merge_requests(&fix.id)
            .unwrap()
            .is_empty()
    );
    assert_eq!(rows(&w, &task)[0].state, ImprovementIssueState::Closed);
}
