// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Fixing improvement issues: the settled-delivery gate, admission in batches, fix PRs, closing
//! and retiring.

use super::improvements::{
    agent, assess, assess_branch, enable, events_of, grant, issues_titled, later, pass, rows,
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

/// Lets the reporting job confirm the issues of fix tasks about to act, as its periodic passes do.
pub(crate) fn confirm(w: &World, at: Timestamp) {
    let errors = w
        .orchestrator
        .improvement_reporter()
        .confirm_fix_issues_at(at)
        .unwrap()
        .unwrap();
    assert!(errors.is_empty(), "{errors:?}");
}

/// Works the next queued attempt, after the reporting job confirmed the issues of fix tasks
/// whose attempts run, and returns its task.
pub(crate) fn work_fix(w: &mut World, script: &Path) -> Task {
    let queued = w
        .orchestrator
        .db
        .list_tasks(Some(TaskState::Working))
        .unwrap();
    assert!(!queued.is_empty());
    confirm(w, Timestamp::now());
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
    // A fix that asked a person, without a result to deliver, gives up its slot: the rest of the
    // batch starts in it instead of waiting for someone to answer.
    let asked = {
        let script = unchanged_agent(&w, "needs_human");
        work_fix(&mut w, &script)
    };
    assert_eq!(asked.state, TaskState::NeedsHuman);
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 1);
    pass(&mut w.orchestrator, later(20));
    assert!(fix_tasks(&w, &first)[2].is_some());
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 2);
    // Its revision takes a slot again, so it waits for a free one like admission.
    let refused = w
        .orchestrator
        .request_revision(&asked.id, "Rename it after all.", "operator")
        .unwrap_err();
    assert!(refused.to_string().contains("fix slot"), "{refused}");
    let state = |w: &World, task: &Task| w.orchestrator.db.get_task(&task.id).unwrap().state;
    assert_eq!(state(&w, &asked), TaskState::NeedsHuman);
    assert_eq!(w.orchestrator.db.list_attempts(&asked.id).unwrap().len(), 1);
    // **Try again** still waits for the fix task: it is not finished.
    let asked_row = rows(&w, &first)
        .into_iter()
        .find(|row| row.fix_task_id.as_deref() == Some(asked.id.as_str()))
        .unwrap();
    assert!(
        w.orchestrator
            .try_fix_again(&asked_row.finding_id, "operator")
            .is_err()
    );

    // The open fix PR is closed: its slot is free again, and the revision takes it.
    let mr = &w
        .orchestrator
        .db
        .list_merge_requests(&published.id)
        .unwrap()[0];
    w.forge.close_as_person("org/role", mr.number);
    pass(&mut w.orchestrator, later(40));
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 1);
    w.orchestrator
        .request_revision(&asked.id, "Rename it after all.", "operator")
        .unwrap();
    assert_eq!(state(&w, &asked), TaskState::Working);
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 2);
}

#[test]
fn fix_tasks_fix_one_issue_and_publish_a_pr_that_closes_it() {
    let mut w = World::new();
    let task = reported(&mut w, FIX_FINDINGS);
    let row = &rows(&w, &task)[0];
    let number = row.issue_number.unwrap();
    // A comment on the issue reaches the fix as data.
    w.forge
        .comment_on_issue("org/role", number, "Also check the docs.")
        .unwrap();
    // The reporter reads the issue once the change landed; admission sends no issue request.
    let source = source_pull(&w, &task);
    merge_as_person(&w, "org/role", source.number);
    pass(&mut w.orchestrator, later(5));
    let requests = w.forge.issue_requests();
    let report = w.orchestrator.tick_at(later(10)).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(w.forge.issue_requests(), requests);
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
    assert_eq!(job.prompt_template_version, 27);
    assert!(job.improvements.is_none());
    let prompt =
        String::from_utf8(w.orchestrator.artifacts.get(&job.task_document).unwrap()).unwrap();
    assert!(prompt.contains(&format!(
        "This task fixes one improvement issue that ArtiDezi opened: #{number} in `role`"
    )));
    assert!(prompt.contains("which here means that the issue no longer applies"));
    assert!(prompt.contains("Do not patch, rewrite or fork a dependency"));
    assert!(prompt.contains("including supported build-time inputs"));
    assert!(prompt.contains("use `needs_human` and name the dependency"));
    assert!(prompt.contains("Do not move a dependency to a pre-release"));
    assert!(prompt.contains("unless the checked-out base already uses a pre-release"));
    assert!(prompt.contains("If no version allowed by this rule makes the fix possible"));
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
    assert_eq!(events_of(&w, &fix, "fix.retired").len(), 1);
    assert!(
        w.orchestrator
            .db
            .list_merge_requests(&fix.id)
            .unwrap()
            .is_empty()
    );
    assert_eq!(rows(&w, &task)[0].state, ImprovementIssueState::Closed);
}

/// The comments on an issue.
pub(crate) fn issue_comments(w: &World, number: u64) -> Vec<String> {
    w.forge
        .list_issue_comments("org/role", number, None)
        .unwrap()
        .into_iter()
        .map(|comment| comment.body)
        .collect()
}

pub(crate) fn issue_open(w: &World, number: u64) -> bool {
    w.forge.issue("org/role", number).unwrap().state == artidezi_forge::IssueState::Open
}

/// One finding in the role.
pub(crate) const ONE_FINDING: &str = r#"{"schema_version": 1, "improvements": [
 {"kind": "new", "repository": "role", "title": "Drop the ignored legacy option",
  "what": "The option has no effect since 2.0.", "why": "It misleads readers.",
  "where": [{"path": "defaults.yml", "anchor": "legacy_option", "line": 3}],
  "suggested_fix": "Remove it."}]}"#;

/// The fix of a single finding, published as a PR; with the row's issue number.
pub(crate) fn published_fix(w: &mut World) -> (Task, Task, PublishedMergeRequest, u64) {
    let task = landed(w, ONE_FINDING);
    pass(&mut w.orchestrator, later(10));
    let number = rows(w, &task)[0].issue_number.unwrap();
    let script = fix_agent(w, "fix.sh");
    let fix = work_fix(w, &script);
    assert_eq!(fix.state, TaskState::AwaitingReview);
    assert_eq!(Some(&fix.id), rows(w, &task)[0].fix_task_id.as_ref());
    let mr = w.orchestrator.db.list_merge_requests(&fix.id).unwrap()[0].clone();
    (task, fix, mr, number)
}

#[test]
fn a_merged_fix_closes_its_issue_when_the_forge_did_not() {
    let mut w = World::new();
    let (task, fix, mr, number) = published_fix(&mut w);
    merge_as_person(&w, "org/role", mr.number);
    // The fake forge ignores closing keywords, as GitHub does for other target branches. The
    // comment's response is lost once; the next pass finds it by its marker.
    w.forge.lose_next_issue_response("org/role");
    let report = pass(&mut w.orchestrator, later(20));
    assert!(
        report.errors.iter().any(|e| e.contains("issue close of")),
        "{:?}",
        report.errors
    );
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::Done
    );
    let row = rows(&w, &task)[0].clone();
    assert!(row.fixed);
    assert_eq!(row.state, ImprovementIssueState::Open);
    assert!(issue_open(&w, number));

    let report = pass(&mut w.orchestrator, later(60));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let row = rows(&w, &task)[0].clone();
    assert_eq!(row.state, ImprovementIssueState::Closed);
    assert!(row.fixed && row.close_comment.is_none());
    assert!(!issue_open(&w, number));
    let comments = issue_comments(&w, number);
    assert_eq!(comments.len(), 1, "{comments:?}");
    assert!(comments[0].starts_with(&format!("Fixed by {}.", mr.url)));
    assert!(comments[0].ends_with(&format!(
        "<!-- artidezi:improvement:{}:close -->",
        row.finding_id
    )));
    for kind in [
        "fix.merged",
        "fix.issue_comment_planned",
        "fix.issue_commented",
        "fix.issue_close_planned",
        "improvement.issue_closed",
    ] {
        assert_eq!(events_of(&w, &task, kind).len(), 1, "{kind}");
    }
    // The fixed row never gets another fix, and nothing is written again.
    pass(&mut w.orchestrator, later(120));
    assert_eq!(issue_comments(&w, number).len(), 1);
    assert_eq!(
        rows(&w, &task)[0].fix_task_id.as_deref(),
        Some(fix.id.as_str())
    );
}

#[test]
fn later_assessments_are_not_shown_fixed_issues_as_closed_ones() {
    let mut w = World::new();
    let (task, _, mr, number) = published_fix(&mut w);
    merge_as_person(&w, "org/role", mr.number);
    let report = pass(&mut w.orchestrator, later(20));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(rows(&w, &task)[0].fixed && !issue_open(&w, number));
    // A person closed another labelled issue: that one is shown as closed.
    let mut theirs = super::improvements::forge_issue(
        70,
        "Not wanted",
        "ann",
        "artidezi-improvement",
        "Leave it.",
    );
    theirs.state = artidezi_forge::IssueState::Closed {
        at: Timestamp::now(),
    };
    w.forge.put_issue("org/role", theirs);
    let closed_numbers = |w: &World, task: &Task| -> Vec<u64> {
        let attempt = w.orchestrator.db.latest_attempt(&task.id).unwrap().unwrap();
        w.orchestrator
            .load_job(&attempt)
            .unwrap()
            .improvements
            .unwrap()
            .snapshot
            .unwrap()
            .repositories
            .iter()
            .find(|r| r.id.as_str() == "role")
            .unwrap()
            .closed
            .iter()
            .map(|issue| issue.number)
            .collect()
    };
    // The listing leaves the fixed issue out.
    let next = assess_branch(&mut w, "renovate/next");
    assert_eq!(closed_numbers(&w, &next), vec![70]);
    let cached = w
        .orchestrator
        .db
        .improvement_issue_snapshot("fake", "org/role", "artidezi-improvement")
        .unwrap()
        .unwrap();
    assert_eq!(
        cached
            .closed_issues
            .as_ref()
            .unwrap()
            .iter()
            .map(|issue| issue.number)
            .collect::<Vec<_>>(),
        vec![70]
    );

    // So does preparation, for a listing taken before the fix was recorded.
    let mut stale = cached.clone();
    let mut fixed = stale.closed_issues.as_ref().unwrap()[0].clone();
    fixed.number = number;
    stale.closed_issues.as_mut().unwrap().push(fixed);
    w.orchestrator
        .db
        .store_improvement_issue_snapshot(&stale)
        .unwrap();
    let script = agent(
        &w,
        "approve_untouched",
        Some(r#"{"schema_version": 1, "improvements": []}"#),
    );
    assert_eq!(w.work(&script), AttemptState::Valid);
    let last = super::improvements::scan_update(&mut w, "renovate/last");
    assert_eq!(closed_numbers(&w, &last), vec![70]);
}

#[test]
fn a_lost_issue_close_is_completed_by_reading_the_issue() {
    let mut w = World::new();
    let (task, _, mr, number) = published_fix(&mut w);
    merge_as_person(&w, "org/role", mr.number);
    // The comment goes through; the close's response is lost.
    w.forge.lose_next_close_issue_response("org/role");
    pass(&mut w.orchestrator, later(20));
    assert!(rows(&w, &task)[0].close_comment.is_some());
    assert!(!issue_open(&w, number));
    let report = pass(&mut w.orchestrator, later(60));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(!issue_open(&w, number));
    assert_eq!(rows(&w, &task)[0].state, ImprovementIssueState::Closed);
}

#[test]
fn a_fix_that_no_longer_applies_closes_the_issue_with_its_summary() {
    let mut w = World::new();
    let task = landed(&mut w, FIX_FINDINGS);
    pass(&mut w.orchestrator, later(10));
    let number = rows(&w, &task)[0].issue_number.unwrap();
    let fix = {
        let script = unchanged_agent(&w, "approve_untouched");
        work_fix(&mut w, &script)
    };
    assert_eq!(fix.state, TaskState::Done);
    assert!(
        w.orchestrator
            .db
            .list_merge_requests(&fix.id)
            .unwrap()
            .is_empty()
    );
    let report = pass(&mut w.orchestrator, later(20));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let row = rows(&w, &task)[0].clone();
    assert_eq!(row.state, ImprovementIssueState::Closed);
    assert!(!row.fixed);
    assert!(!issue_open(&w, number));
    let comments = issue_comments(&w, number);
    assert!(
        comments[0].starts_with("ArtiDezi's fix found that this no longer applies as of `"),
        "{comments:?}"
    );
    assert!(comments[0].contains("The option is already gone."));
}

#[test]
fn a_revision_that_no_longer_applies_closes_its_own_pr() {
    let mut w = World::new();
    let (task, fix, mr, number) = published_fix(&mut w);
    w.orchestrator
        .request_revision(&fix.id, "Check again", "operator")
        .unwrap();
    // The close's response is lost: delivery is retried and only records it.
    w.forge.lose_next_close_response("org/role");
    let revised = {
        let script = unchanged_agent(&w, "approve_untouched");
        work_fix(&mut w, &script)
    };
    assert_eq!(revised.state, TaskState::WaitingToRetry);
    assert_eq!(
        w.forge
            .get_merge_request("org/role", mr.number)
            .unwrap()
            .state,
        RemoteState::Closed
    );
    let report = pass(&mut w.orchestrator, later(60));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::Done
    );
    assert_eq!(
        w.forge.close_comments("org/role", mr.number),
        vec![format!("Closed because #{number} no longer applies.")]
    );
    assert_eq!(
        w.orchestrator.db.list_merge_requests(&fix.id).unwrap()[0].state,
        MergeRequestState::Closed
    );
    assert_eq!(events_of(&w, &fix, "fix.close_planned").len(), 1);
    // Not declined: ArtiDezi closed it.
    pass(&mut w.orchestrator, later(120));
    let row = rows(&w, &task)[0].clone();
    assert!(!row.declined);
    assert_eq!(row.state, ImprovementIssueState::Closed);
}

#[test]
fn a_fix_pr_closed_unmerged_declines_the_fix() {
    let mut w = World::new();
    let (task, fix, mr, number) = published_fix(&mut w);
    w.forge.close_as_person("org/role", mr.number);
    let report = pass(&mut w.orchestrator, later(20));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::Closed
    );
    let row = rows(&w, &task)[0].clone();
    assert!(row.declined);
    assert_eq!(row.state, ImprovementIssueState::Open);
    assert!(issue_open(&w, number));
    // No new fix starts for it, and its slot is free.
    pass(&mut w.orchestrator, later(30));
    assert_eq!(
        rows(&w, &task)[0].fix_task_id.as_deref(),
        Some(fix.id.as_str())
    );
    assert_eq!(events_of(&w, &task, "fix.declined").len(), 1);
}

#[test]
fn the_pr_of_a_fix_task_a_person_closed_still_counts_when_merged() {
    let mut w = World::new();
    let (task, fix, mr, number) = published_fix(&mut w);
    w.orchestrator.close_task(&fix.id, "operator").unwrap();
    pass(&mut w.orchestrator, later(20));
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 1);
    merge_as_person(&w, "org/role", mr.number);
    pass(&mut w.orchestrator, later(30));
    let row = rows(&w, &task)[0].clone();
    assert!(row.fixed);
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::Closed
    );
    pass(&mut w.orchestrator, later(40));
    assert!(!issue_open(&w, number));
    assert_eq!(rows(&w, &task)[0].state, ImprovementIssueState::Closed);
}

#[test]
fn a_closed_issue_retires_its_running_fix_and_closes_its_pr() {
    let mut w = World::new();
    let (task, fix, mr, number) = published_fix(&mut w);
    w.orchestrator
        .request_revision(&fix.id, "Check again", "operator")
        .unwrap();
    let running = w.orchestrator.db.latest_attempt(&fix.id).unwrap().unwrap();
    w.forge.close_issue("org/role", number).unwrap();
    // The reporter ends the row; the next maintenance retires the fix. The PR close's response
    // is lost once; the next pass finds the PR closed under its plan.
    pass(&mut w.orchestrator, later(20));
    assert_eq!(rows(&w, &task)[0].state, ImprovementIssueState::Closed);
    w.forge.lose_next_close_response("org/role");
    let report = pass(&mut w.orchestrator, later(30));
    assert!(!report.errors.is_empty());
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::Closed
    );
    assert!(
        w.orchestrator
            .db
            .get_attempt(&running.id)
            .unwrap()
            .state
            .is_terminal()
    );
    let report = pass(&mut w.orchestrator, later(40));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(
        w.orchestrator.db.list_merge_requests(&fix.id).unwrap()[0].state,
        MergeRequestState::Closed
    );
    assert_eq!(
        w.forge.close_comments("org/role", mr.number),
        vec![format!("Closed because #{number} was closed.")]
    );
    assert_eq!(events_of(&w, &fix, "fix.retired").len(), 1);
    assert_eq!(events_of(&w, &fix, "fix.close_planned").len(), 1);
    assert_eq!(events_of(&w, &fix, "merge_request.closed").len(), 1);
    assert!(!rows(&w, &task)[0].declined);
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 0);
}

#[test]
fn a_fix_pr_someone_changed_stays_open_when_its_issue_ends() {
    let mut w = World::new();
    let (task, fix, mr, number) = published_fix(&mut w);
    w.forge.push_to_merge_request("org/role", mr.number);
    w.forge.close_issue("org/role", number).unwrap();
    pass(&mut w.orchestrator, later(20));
    pass(&mut w.orchestrator, later(30));
    pass(&mut w.orchestrator, later(40));
    assert_eq!(
        w.forge
            .get_merge_request("org/role", mr.number)
            .unwrap()
            .state,
        RemoteState::Open
    );
    let row = rows(&w, &task)[0].clone();
    assert!(
        row.observation
            .as_deref()
            .is_some_and(|note| note.contains("changed since ArtiDezi published it")),
        "{row:?}"
    );
    assert_eq!(events_of(&w, &fix, "fix.close_conflict").len(), 1);
    assert_eq!(events_of(&w, &task, "improvement.fix_left_open").len(), 1);
    // The PR keeps its slot until someone merges or closes it.
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 1);
}

#[test]
fn reconciliation_ends_rows_whose_issue_lost_its_label_or_was_deleted() {
    let mut w = World::new();
    let task = reported(&mut w, THREE_FINDINGS);
    let numbers: Vec<u64> = rows(&w, &task)
        .iter()
        .map(|row| row.issue_number.unwrap())
        .collect();
    let mut unlabelled = w.forge.issue("org/role", numbers[0]).unwrap();
    unlabelled.labels.clear();
    w.forge.put_issue("org/role", unlabelled);
    w.forge.delete_issue("org/role", numbers[1]);
    // Out of the label's listing and unreadable: the row keeps its state, noted.
    let mut hidden = w.forge.issue("org/role", numbers[2]).unwrap();
    hidden.labels.clear();
    w.forge.put_issue("org/role", hidden);
    w.forge.deny_issue_reads("org/role", numbers[2]);
    let report = pass(&mut w.orchestrator, later(10));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let rows = rows(&w, &task);
    assert_eq!(rows[0].state, ImprovementIssueState::Unlabelled);
    assert_eq!(rows[1].state, ImprovementIssueState::Gone);
    assert_eq!(rows[2].state, ImprovementIssueState::Open);
    assert!(
        rows[2]
            .observation
            .as_deref()
            .is_some_and(|note| note.contains("could not be read")),
        "{:?}",
        rows[2]
    );
    assert_eq!(
        events_of(&w, &task, "improvement.issue_unlabelled").len(),
        1
    );
    assert_eq!(events_of(&w, &task, "improvement.issue_gone").len(), 1);
}

#[test]
fn a_declined_fix_can_be_tried_again_once_its_pr_is_closed() {
    let mut w = World::new();
    let (task, fix, mr, _) = published_fix(&mut w);
    let finding = rows(&w, &task)[0].finding_id.clone();
    // Not while the fix PR is open.
    assert!(w.orchestrator.try_fix_again(&finding, "operator").is_err());
    w.forge.close_as_person("org/role", mr.number);
    pass(&mut w.orchestrator, later(20));
    assert!(rows(&w, &task)[0].declined);
    let row = w.orchestrator.try_fix_again(&finding, "operator").unwrap();
    assert!(!row.declined && row.fix_task_id.is_none());
    assert_eq!(events_of(&w, &task, "fix.retry_requested").len(), 1);
    // The new fix starts from a fresh read of the issue: the reporter reads it, the next
    // maintenance admits it.
    pass(&mut w.orchestrator, later(30));
    assert!(fix_tasks(&w, &task)[0].is_none());
    pass(&mut w.orchestrator, later(31));
    let again = fix_tasks(&w, &task)[0].clone().unwrap();
    assert_ne!(again.id, fix.id);
    assert_eq!(again.kind, TaskKind::Improvement);
    assert_eq!(again.state, TaskState::Working);
    assert!(w.orchestrator.try_fix_again(&finding, "operator").is_err());
}

/// Moves the role's `main` with a change to CHANGES.md that conflicts with any fix.
fn move_main_conflicting(w: &World, content: &str) {
    let repo = git2::Repository::open(w.forge.repo_path("org/role")).unwrap();
    let head = repo.refname_to_id("refs/heads/main").unwrap();
    seed(
        &repo,
        Some(head),
        "CHANGES.md",
        content,
        "Rewrite the changelog",
    );
}

#[test]
fn a_conflicting_fix_pr_is_revised_on_the_new_base_twice_then_waits_for_a_person() {
    let mut w = World::new();
    let (task, fix, mr, _) = published_fix(&mut w);
    // The target moved without touching the fix: nothing to do.
    let repo = git2::Repository::open(w.forge.repo_path("org/role")).unwrap();
    let head = repo.refname_to_id("refs/heads/main").unwrap();
    seed(
        &repo,
        Some(head),
        "OTHER.md",
        "unrelated\n",
        "Unrelated change",
    );
    pass(&mut w.orchestrator, later(20));
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::AwaitingReview
    );
    for round in 1..=2 {
        move_main_conflicting(&w, &format!("rewritten {round}\n"));
        let report = pass(&mut w.orchestrator, later(20 + round * 10));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(
            w.orchestrator.db.get_task(&fix.id).unwrap().state,
            TaskState::Working
        );
        let revised = {
            let script = fix_agent(&w, &format!("fix-{round}.sh"));
            work_fix(&mut w, &script)
        };
        assert_eq!(revised.state, TaskState::AwaitingReview);
        // The same PR, updated on the new base.
        let mrs = w.orchestrator.db.list_merge_requests(&fix.id).unwrap();
        assert_eq!(mrs.len(), 1);
        assert_eq!(mrs[0].number, mr.number);
        assert_ne!(mrs[0].head_commit, mr.head_commit);
        let pull = w.forge.get_merge_request("org/role", mr.number).unwrap();
        assert_eq!(pull.head_commit.as_str(), mrs[0].head_commit);
    }
    assert_eq!(events_of(&w, &fix, "fix.conflict_revision").len(), 2);
    // A third conflict waits for a person, once.
    move_main_conflicting(&w, "rewritten 3\n");
    pass(&mut w.orchestrator, later(60));
    pass(&mut w.orchestrator, later(70));
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::AwaitingReview
    );
    assert_eq!(events_of(&w, &fix, "fix.conflict_revision").len(), 2);
    let attention = events_of(&w, &fix, "fix.needs_attention");
    assert_eq!(attention.len(), 1);
    assert!(
        attention[0].payload["reason"]
            .as_str()
            .unwrap()
            .contains("after 2 revisions")
    );
    // The PR is still observed: closing it declines the fix.
    w.forge.close_as_person("org/role", mr.number);
    pass(&mut w.orchestrator, later(80));
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::Closed
    );
    assert!(rows(&w, &task)[0].declined);
}

#[test]
fn a_fix_pr_someone_else_pushed_to_is_not_revised() {
    let mut w = World::new();
    let (_, fix, mr, _) = published_fix(&mut w);
    w.forge.push_to_merge_request("org/role", mr.number);
    move_main_conflicting(&w, "rewritten\n");
    pass(&mut w.orchestrator, later(20));
    pass(&mut w.orchestrator, later(30));
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::AwaitingReview
    );
    assert!(events_of(&w, &fix, "fix.conflict_revision").is_empty());
    let attention = events_of(&w, &fix, "fix.needs_attention");
    assert_eq!(attention.len(), 1);
    assert!(
        attention[0].payload["reason"]
            .as_str()
            .unwrap()
            .contains("someone else pushed")
    );
}

#[test]
fn a_lost_fix_pr_creation_is_found_again_instead_of_opened_twice() {
    let mut w = World::new();
    let task = landed(&mut w, ONE_FINDING);
    pass(&mut w.orchestrator, later(10));
    w.forge.lose_next_create_response("org/role");
    let fix = {
        let script = fix_agent(&w, "fix.sh");
        work_fix(&mut w, &script)
    };
    assert_eq!(fix.state, TaskState::WaitingToRetry);
    let report = pass(&mut w.orchestrator, later(60));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::AwaitingReview
    );
    let mrs = w.orchestrator.db.list_merge_requests(&fix.id).unwrap();
    assert_eq!(mrs.len(), 1);
    let number = rows(&w, &task)[0].issue_number.unwrap();
    let pulls = w
        .forge
        .proposals_for_branch("org/role", &format!("artidezi/{}", fix.id))
        .unwrap();
    assert_eq!(pulls.len(), 1);
    assert!(pulls[0].title.starts_with(&format!("Fix #{number}: ")));
}

#[test]
fn a_fix_pr_whose_creation_receipt_was_lost_is_closed_when_its_issue_ends() {
    let mut w = World::new();
    let task = landed(&mut w, ONE_FINDING);
    pass(&mut w.orchestrator, later(10));
    w.forge.lose_next_create_response("org/role");
    let fix = {
        let script = fix_agent(&w, "fix.sh");
        work_fix(&mut w, &script)
    };
    assert_eq!(fix.state, TaskState::WaitingToRetry);
    assert!(
        w.orchestrator
            .db
            .list_merge_requests(&fix.id)
            .unwrap()
            .is_empty()
    );
    let number = rows(&w, &task)[0].issue_number.unwrap();
    w.forge.close_issue("org/role", number).unwrap();
    // The reporter sees the closure before the delivery retry: the retry retires the fix.
    let errors = w
        .orchestrator
        .report_improvement_issues_at(later(30))
        .unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(rows(&w, &task)[0].state, ImprovementIssueState::Closed);
    pass(&mut w.orchestrator, later(60));
    pass(&mut w.orchestrator, later(70));
    let pulls = w
        .forge
        .proposals_for_branch("org/role", &format!("artidezi/{}", fix.id))
        .unwrap();
    assert_eq!(pulls.len(), 1);
    assert_eq!(pulls[0].state, RemoteState::Closed);
    assert_eq!(
        w.forge.close_comments("org/role", pulls[0].number),
        vec![format!("Closed because #{number} was closed.")]
    );
    assert_eq!(events_of(&w, &fix, "fix.publication_recovered").len(), 1);
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 0);
}

#[test]
fn an_unresolved_fix_publication_keeps_its_slot_until_its_branch_is_read() {
    let mut w = World::new();
    let task = landed(&mut w, ONE_FINDING);
    pass(&mut w.orchestrator, later(10));
    w.forge.lose_next_create_response("org/role");
    let fix = {
        let script = fix_agent(&w, "fix.sh");
        work_fix(&mut w, &script)
    };
    assert_eq!(fix.state, TaskState::WaitingToRetry);
    // A person closes the task before its publication was retried: the PR the lost response
    // created still takes the slot, and its merge still fixes the row.
    w.orchestrator.close_task(&fix.id, "operator").unwrap();
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 1);
    let finding = rows(&w, &task)[0].finding_id.clone();
    assert!(w.orchestrator.try_fix_again(&finding, "operator").is_err());
    pass(&mut w.orchestrator, later(20));
    let mrs = w.orchestrator.db.list_merge_requests(&fix.id).unwrap();
    assert_eq!(mrs.len(), 1);
    assert_eq!(mrs[0].state, MergeRequestState::Open);
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 1);
    merge_as_person(&w, "org/role", mrs[0].number);
    pass(&mut w.orchestrator, later(30));
    assert!(rows(&w, &task)[0].fixed);
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 0);
}

/// A fix on a GitHub forge, published and merged; returns the fix task.
fn merged_github_fix(w: &mut World, keep_improvements: bool) -> Task {
    let fix = github_fix_merged_by_person(w);
    if !keep_improvements {
        w.orchestrator
            .config
            .projects
            .get_mut("roles")
            .unwrap()
            .improvements = None;
    }
    assert_eq!(
        w.orchestrator.reconcile_task(&fix.id).unwrap(),
        TaskState::Done
    );
    fix
}

/// A fix on a GitHub forge, published and merged by a person, before ArtiDezi saw the merge.
fn github_fix_merged_by_person(w: &mut World) -> Task {
    // Before the assessment, as `landed` would do it: the forge's instance, provider included,
    // is frozen for its issues.
    enable(w, PullRequestMode::Publish);
    grant(w);
    w.orchestrator
        .config
        .forges
        .get_mut("fake")
        .unwrap()
        .provider = artidezi_config::model::ForgeProvider::Github;
    let task = assess(w);
    let script = agent(w, "approve_untouched", Some(ONE_FINDING));
    assert_eq!(w.work(&script), AttemptState::Valid);
    let report = pass(&mut w.orchestrator, Timestamp::now());
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let source = source_pull(w, &task);
    merge_as_person(w, "org/role", source.number);
    let report = pass(&mut w.orchestrator, later(5));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(rows(w, &task).iter().all(|row| row.gate.is_some()));
    pass(&mut w.orchestrator, later(10));
    let fix = {
        let script = fix_agent(w, "fix.sh");
        work_fix(w, &script)
    };
    assert_eq!(fix.state, TaskState::AwaitingReview);
    let mr = w.orchestrator.db.list_merge_requests(&fix.id).unwrap()[0].clone();
    merge_as_person(w, "org/role", mr.number);
    fix
}

#[test]
fn a_merged_github_fix_pr_cleans_up_its_branch_under_the_fix_authority() {
    let mut w = World::new();
    let fix = merged_github_fix(&mut w, true);
    let skipped = events_of(&w, &fix, "merge_request.branch_delete_skipped");
    assert!(skipped.is_empty(), "{skipped:?}");
    assert_eq!(events_of(&w, &fix, "merge_request.branch_deleted").len(), 1);
    let repo = git2::Repository::open(w.forge.repo_path("org/role")).unwrap();
    assert!(
        repo.find_reference(&format!("refs/heads/artidezi/{}", fix.id))
            .is_err()
    );
}

#[test]
fn fix_branch_cleanup_needs_the_current_fix_authority() {
    let mut w = World::new();
    let fix = merged_github_fix(&mut w, false);
    let skipped = events_of(&w, &fix, "merge_request.branch_delete_skipped");
    assert_eq!(skipped.len(), 1);
    assert_eq!(
        skipped[0].payload["reason"],
        "publication authority no longer permits cleanup"
    );
    assert!(events_of(&w, &fix, "merge_request.branch_deleted").is_empty());
}

#[test]
fn a_conflict_revision_that_fails_before_it_is_queued_uses_no_revision() {
    let mut w = World::new();
    let (_, fix, _, _) = published_fix(&mut w);
    move_main_conflicting(&w, "rewritten\n");
    let effects = |w: &mut World, allowed: bool| {
        w.orchestrator
            .config
            .projects
            .get_mut("roles")
            .unwrap()
            .effects
            .publish_adaptation_merge_requests = allowed;
    };
    // The revision is refused for as long as the fix may not publish; each check tries again.
    effects(&mut w, false);
    for _ in 0..3 {
        assert_eq!(
            w.orchestrator.reconcile_task(&fix.id).unwrap(),
            TaskState::AwaitingReview
        );
    }
    assert!(events_of(&w, &fix, "fix.conflict_revision").is_empty());
    assert_eq!(w.orchestrator.db.list_attempts(&fix.id).unwrap().len(), 1);
    effects(&mut w, true);
    assert_eq!(
        w.orchestrator.reconcile_task(&fix.id).unwrap(),
        TaskState::Working
    );
    let attempts = w.orchestrator.db.list_attempts(&fix.id).unwrap();
    assert_eq!(attempts.len(), 2);
    let revisions = events_of(&w, &fix, "fix.conflict_revision");
    assert_eq!(revisions.len(), 1);
    assert_eq!(
        revisions[0].attempt_id.as_deref(),
        Some(attempts[1].id.as_str())
    );
}

#[test]
fn admission_uses_the_reporters_recent_read_of_the_issue_and_waits_without_one() {
    let mut w = World::new();
    let task = reported(&mut w, ONE_FINDING);
    let number = rows(&w, &task)[0].issue_number.unwrap();
    for n in 1..=25 {
        w.forge
            .comment_on_issue("org/role", number, &format!("Note {n:02}"))
            .unwrap();
    }
    let source = source_pull(&w, &task);
    merge_as_person(&w, "org/role", source.number);
    pass(&mut w.orchestrator, later(5));
    // Too old a read: the batch waits for the reporter's next one.
    w.orchestrator.tick_at(later(60)).unwrap();
    assert!(fix_tasks(&w, &task)[0].is_none());
    // The next read finds that the issue is no longer ArtiDezi's: left out.
    let mut issue = w.forge.issue("org/role", number).unwrap();
    let original = issue.clone();
    issue.body = "Rewritten by someone.".into();
    w.forge.put_issue("org/role", issue);
    pass(&mut w.orchestrator, later(61));
    w.orchestrator.tick_at(later(62)).unwrap();
    assert!(fix_tasks(&w, &task)[0].is_none());
    // Restored, read again and admitted.
    w.forge.put_issue("org/role", original);
    pass(&mut w.orchestrator, later(75));
    w.orchestrator.tick_at(later(76)).unwrap();
    let fix = fix_tasks(&w, &task)[0].clone().unwrap();
    let attempt = w.orchestrator.db.latest_attempt(&fix.id).unwrap().unwrap();
    let job = w.orchestrator.load_job(&attempt).unwrap();
    let prompt =
        String::from_utf8(w.orchestrator.artifacts.get(&job.task_document).unwrap()).unwrap();
    assert!(prompt.contains("Latest comments, oldest first (20 of 25):"));
    assert!(prompt.contains("Note 06") && prompt.contains("Note 25"));
    assert!(!prompt.contains("Note 05"));
}

#[test]
fn issue_reads_reconciliation_and_admission_leave_rows_of_another_instance_alone() {
    let mut w = World::new();
    let task = reported(&mut w, ONE_FINDING);
    let row = rows(&w, &task)[0].clone();
    let number = row.issue_number.unwrap();
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    let source = source_pull(&w, &task);
    merge_as_person(&w, "org/role", source.number);
    // Read on the right instance, then the forge points at another one with the same bot login,
    // where the repository exists but the issue does not.
    pass(&mut w.orchestrator, later(5));
    let (read, read_at) = w
        .orchestrator
        .db
        .fix_context(&row.finding_id)
        .unwrap()
        .unwrap();
    assert!(read.foreign.is_none());
    let issue = w.forge.issue("org/role", number).unwrap();
    repoint(&mut w, "https://forge.example.org/api/v1");
    w.forge.delete_issue("org/role", number);
    w.orchestrator.tick_at(later(6)).unwrap();
    assert!(fix_tasks(&w, &task)[0].is_none());
    // Neither reconciliation nor the issue read reads there: the row keeps its state and its
    // last read, noted as left for its instance, and admission leaves it out.
    let report = pass(&mut w.orchestrator, later(20));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let left = rows(&w, &task)[0].clone();
    assert_eq!(left.state, ImprovementIssueState::Open);
    assert!(
        left.observation
            .as_deref()
            .is_some_and(|note| note.contains("another forge instance")),
        "{left:?}"
    );
    assert!(events_of(&w, &task, "improvement.issue_gone").is_empty());
    let (kept, kept_at) = w
        .orchestrator
        .db
        .fix_context(&row.finding_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        (kept.foreign, kept.title, kept_at),
        (None, read.title, read_at)
    );
    w.orchestrator.tick_at(later(21)).unwrap();
    assert!(fix_tasks(&w, &task)[0].is_none());

    // Pointed back: reconciled, read again and admitted.
    repoint(&mut w, &original);
    w.forge.put_issue("org/role", issue);
    let report = pass(&mut w.orchestrator, later(35));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let row = rows(&w, &task)[0].clone();
    assert_eq!(row.state, ImprovementIssueState::Open);
    assert!(row.observation.is_none(), "{row:?}");
    w.orchestrator.tick_at(later(36)).unwrap();
    assert!(fix_tasks(&w, &task)[0].is_some());
}

#[test]
fn an_equivalent_api_base_url_is_the_same_instance() {
    let mut w = World::new();
    let task = reported(&mut w, ONE_FINDING);
    let source = source_pull(&w, &task);
    merge_as_person(&w, "org/role", source.number);
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    let (scheme, rest) = original.split_once("://").unwrap();
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let port = if scheme == "https" { 443 } else { 80 };
    repoint(
        &mut w,
        &format!(
            "{}://{}:{port}/{path}/",
            scheme.to_uppercase(),
            host.to_uppercase()
        ),
    );
    let report = pass(&mut w.orchestrator, later(5));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let row = rows(&w, &task)[0].clone();
    assert!(row.observation.is_none(), "{row:?}");
    w.orchestrator.tick_at(later(10)).unwrap();
    assert!(fix_tasks(&w, &task)[0].is_some());
}

/// Points the fake forge at another API base URL, with the same bot login.
fn repoint(w: &mut World, url: &str) {
    w.orchestrator
        .config
        .forges
        .get_mut("fake")
        .unwrap()
        .api_base_url = url.into();
}

#[test]
fn a_fix_waits_for_its_issues_instance_instead_of_retiring() {
    let mut w = World::new();
    let task = landed(&mut w, ONE_FINDING);
    w.orchestrator.tick_at(later(10)).unwrap();
    let fix = fix_tasks(&w, &task)[0].clone().unwrap();
    let script = fix_agent(&w, "fix.sh");
    assert_eq!(w.work(&script), AttemptState::Valid);
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    repoint(&mut w, "https://forge.example.org/api/v1");
    // Nothing is confirmed on another instance, so the result keeps waiting.
    let requests = w.forge.issue_requests();
    confirm(&w, Timestamp::now());
    assert_eq!(w.forge.issue_requests(), requests);
    w.orchestrator.tick_at(later(11)).unwrap();
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::WaitingToRetry
    );
    assert!(events_of(&w, &fix, "fix.retired").is_empty());
    assert_eq!(rows(&w, &task)[0].state, ImprovementIssueState::Open);
    // Pointed back, confirmed and published.
    repoint(&mut w, &original);
    confirm(&w, Timestamp::now());
    w.orchestrator.tick_at(later(12)).unwrap();
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::AwaitingReview
    );
}

#[test]
fn an_issue_close_waits_for_its_instance_instead_of_being_dropped() {
    let mut w = World::new();
    let (task, _, mr, number) = published_fix(&mut w);
    merge_as_person(&w, "org/role", mr.number);
    w.forge.fail_next_issue_write("org/role");
    let report = pass(&mut w.orchestrator, later(20));
    assert!(
        report.errors.iter().any(|e| e.contains("issue close of")),
        "{:?}",
        report.errors
    );
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    repoint(&mut w, "https://forge.example.org/api/v1");
    let report = pass(&mut w.orchestrator, later(60));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let row = rows(&w, &task)[0].clone();
    assert_eq!(row.state, ImprovementIssueState::Open);
    assert!(row.close_comment.is_some(), "{row:?}");
    assert!(events_of(&w, &task, "improvement.write_refused").is_empty());
    assert!(issue_open(&w, number));
    repoint(&mut w, &original);
    let report = pass(&mut w.orchestrator, later(120));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(rows(&w, &task)[0].state, ImprovementIssueState::Closed);
    assert!(!issue_open(&w, number));
}

#[test]
fn issues_wait_for_the_instance_their_assessment_was_resolved_against() {
    let mut w = World::new();
    enable(&mut w, PullRequestMode::Publish);
    grant(&w);
    let task = assess(&mut w);
    let script = agent(&w, "approve_untouched", Some(ONE_FINDING));
    assert_eq!(w.work(&script), AttemptState::Valid);
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    repoint(&mut w, "https://forge.example.org/api/v1");
    let report = pass(&mut w.orchestrator, Timestamp::now());
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let row = rows(&w, &task)[0].clone();
    assert_eq!(row.state, ImprovementIssueState::Pending);
    assert!(row.issue_number.is_none());
    assert!(
        row.observation
            .as_deref()
            .is_some_and(|note| note.contains("another forge instance")),
        "{row:?}"
    );
    repoint(&mut w, &original);
    let report = pass(&mut w.orchestrator, later(10));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let row = rows(&w, &task)[0].clone();
    assert_eq!(row.state, ImprovementIssueState::Open);
    assert!(
        row.issue_number.is_some() && row.observation.is_none(),
        "{row:?}"
    );
}

#[test]
fn retiring_a_fix_whose_pr_a_person_merged_records_the_fix() {
    let mut w = World::new();
    let (task, fix, mr, number) = published_fix(&mut w);
    w.orchestrator.close_task(&fix.id, "operator").unwrap();
    merge_as_person(&w, "org/role", mr.number);
    w.forge.close_issue("org/role", number).unwrap();
    let errors = w
        .orchestrator
        .report_improvement_issues_at(later(20))
        .unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(rows(&w, &task)[0].state, ImprovementIssueState::Closed);
    // Retirement finds the PR merged instead of closing it.
    let report = w.orchestrator.tick_at(later(21)).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(
        w.orchestrator.db.list_merge_requests(&fix.id).unwrap()[0].state,
        MergeRequestState::Merged
    );
    let row = rows(&w, &task)[0].clone();
    assert!(row.fixed, "merged receipt persisted without fixed outcome");
    // The issue is already closed: nothing is queued for it.
    assert!(row.close_comment.is_none());
    assert_eq!(events_of(&w, &task, "fix.merged").len(), 1);
}

#[test]
fn a_fix_that_no_longer_applies_after_a_person_merged_it_records_the_fix() {
    let mut w = World::new();
    let (task, fix, mr, number) = published_fix(&mut w);
    w.orchestrator
        .request_revision(&fix.id, "Check again", "operator")
        .unwrap();
    merge_as_person(&w, "org/role", mr.number);
    let revised = {
        let script = unchanged_agent(&w, "approve_untouched");
        work_fix(&mut w, &script)
    };
    assert_eq!(revised.state, TaskState::Done);
    assert_eq!(
        w.orchestrator.db.list_merge_requests(&fix.id).unwrap()[0].state,
        MergeRequestState::Merged
    );
    let row = rows(&w, &task)[0].clone();
    assert!(row.fixed, "merged receipt persisted without fixed outcome");
    assert!(events_of(&w, &task, "fix.no_longer_applies").is_empty());
    assert!(
        w.orchestrator
            .try_fix_again(&row.finding_id, "operator")
            .is_err()
    );
    // The issue is still open: it is closed as fixed, not as no longer applying.
    let report = pass(&mut w.orchestrator, later(20));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(!issue_open(&w, number));
    let comments = issue_comments(&w, number);
    assert!(
        comments[0].starts_with(&format!("Fixed by {}.", mr.url)),
        "{comments:?}"
    );
}

#[test]
fn a_revised_fix_whose_pr_a_person_merged_records_the_fix() {
    let mut w = World::new();
    let (task, fix, mr, _) = published_fix(&mut w);
    w.orchestrator
        .request_revision(&fix.id, "Also update the docs", "operator")
        .unwrap();
    merge_as_person(&w, "org/role", mr.number);
    let revised = {
        let script = fix_agent(&w, "fix.sh");
        work_fix(&mut w, &script)
    };
    assert_eq!(revised.state, TaskState::Done);
    assert_eq!(
        w.orchestrator.db.list_merge_requests(&fix.id).unwrap()[0].state,
        MergeRequestState::Merged
    );
    let row = rows(&w, &task)[0].clone();
    assert!(row.fixed);
    assert!(row.close_comment.is_some());
}

#[test]
fn a_fix_result_acts_only_on_a_fresh_confirmation_of_its_issue() {
    let mut w = World::new();
    let task = landed(&mut w, ONE_FINDING);
    // Admitted by maintenance alone: the reporting job has not confirmed the issue yet.
    w.orchestrator.tick_at(later(10)).unwrap();
    let fix = fix_tasks(&w, &task)[0].clone().unwrap();
    let requests = w.forge.issue_requests();
    let script = fix_agent(&w, "fix.sh");
    assert_eq!(w.work(&script), AttemptState::Valid);
    // The accepted result waits, without an issue request in the controller operation.
    assert_eq!(w.forge.issue_requests(), requests);
    let waiting = |w: &World| {
        assert_eq!(
            w.orchestrator.db.get_task(&fix.id).unwrap().state,
            TaskState::WaitingToRetry
        );
        assert!(
            w.orchestrator
                .db
                .list_merge_requests(&fix.id)
                .unwrap()
                .is_empty()
        );
    };
    waiting(&w);
    assert_eq!(events_of(&w, &fix, "fix.confirmation_awaited").len(), 1);
    // Maintenance leaves it waiting, and sends no issue request either.
    w.orchestrator.tick_at(later(11)).unwrap();
    waiting(&w);
    assert_eq!(w.forge.issue_requests(), requests);
    assert!(events_of(&w, &fix, "delivery.retry_started").is_empty());
    // A confirmation older than ten minutes does not count.
    confirm(&w, Timestamp::now() - SignedDuration::from_mins(20));
    assert!(w.forge.issue_requests() > requests);
    w.orchestrator.tick_at(later(12)).unwrap();
    waiting(&w);
    // A fresh one lets the result publish, without using a delivery retry.
    confirm(&w, Timestamp::now());
    w.orchestrator.tick_at(later(13)).unwrap();
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::AwaitingReview
    );
    assert_eq!(
        w.orchestrator
            .db
            .list_merge_requests(&fix.id)
            .unwrap()
            .len(),
        1
    );
    assert!(events_of(&w, &fix, "delivery.retry_scheduled").is_empty());
}

#[test]
fn a_slow_issue_forge_never_holds_up_an_arriving_verdict() {
    let mut w = World::new();
    let task = landed(&mut w, ONE_FINDING);
    w.orchestrator.tick_at(later(10)).unwrap();
    let fix = fix_tasks(&w, &task)[0].clone().unwrap();
    let script = fix_agent(&w, "fix.sh");
    assert_eq!(w.work(&script), AttemptState::Valid);
    // Another update arrives while the reporting job confirms the fix's issue on a slow forge.
    let update = assess_branch(&mut w, "renovate/other");
    let delay = std::time::Duration::from_secs(5);
    w.forge.delay_issue_requests(delay);
    w.orchestrator.improvement_reporting_deadline = delay + std::time::Duration::from_secs(1);
    let reporter = w.orchestrator.improvement_reporter();
    let started = std::time::Instant::now();
    let reporting = std::thread::spawn(move || reporter.report_at(Timestamp::now()));
    std::thread::sleep(std::time::Duration::from_millis(200));
    let script = agent(&w, "approve_untouched", None);
    assert_eq!(w.work(&script), AttemptState::Valid);
    assert!(started.elapsed() < delay, "{:?}", started.elapsed());
    let assessed = w.orchestrator.db.get_task(&update.id).unwrap();
    assert!(
        !matches!(
            assessed.state,
            TaskState::Working | TaskState::WaitingToRetry
        ),
        "{:?}",
        assessed.state
    );
    reporting.join().unwrap().unwrap();
    // The confirmation the reporter gave lets the fix publish on the next maintenance.
    w.forge.delay_issue_requests(std::time::Duration::ZERO);
    w.orchestrator.tick_at(later(20)).unwrap();
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::AwaitingReview
    );
}

/// Findings in the role, one per title.
fn findings(count: usize) -> String {
    let improvements: Vec<_> = (0..count)
        .map(|i| {
            serde_json::json!({
                "kind": "new", "repository": "role", "title": format!("Clean up leftover {i}"),
                "what": format!("Leftover {i} has no effect."), "why": "It misleads readers.",
                "where": [{"path": "defaults.yml", "anchor": format!("leftover_{i}")}],
                "suggested_fix": "Remove it.",
            })
        })
        .collect();
    serde_json::json!({"schema_version": 1, "improvements": improvements}).to_string()
}

/// Runs a reporter's confirmation pass at `at`, and returns its problems.
fn confirm_with_errors(w: &World, at: Timestamp) -> Vec<String> {
    w.orchestrator
        .improvement_reporter()
        .confirm_fix_issues_at(at)
        .unwrap()
        .unwrap()
}

/// Whether the reporter confirmed the row's issue for its fix task's latest attempt around `at`
/// (stored times keep microseconds), not by an earlier pass or one ahead of it.
fn confirmed(w: &World, row: &ImprovementIssue, at: Timestamp) -> bool {
    let row = w
        .orchestrator
        .db
        .get_improvement_issue(&row.finding_id)
        .unwrap()
        .unwrap();
    let task = row.fix_task_id.unwrap();
    let attempt = w.orchestrator.db.latest_attempt(&task).unwrap().unwrap();
    w.orchestrator
        .db
        .fix_confirmation(&row.finding_id)
        .unwrap()
        .is_some_and(|(confirmation, read_at)| {
            confirmation.task_id == task
                && confirmation.attempt_id == attempt.id
                && read_at >= at - SignedDuration::from_secs(1)
                && read_at <= at + SignedDuration::from_mins(1)
        })
}

#[test]
fn issues_whose_confirmation_keeps_failing_never_crowd_out_the_others() {
    let mut w = World::new();
    enable(&mut w, PullRequestMode::Publish);
    grant(&w);
    let improvements = w
        .orchestrator
        .config
        .projects
        .get_mut("roles")
        .unwrap()
        .improvements
        .as_mut()
        .unwrap();
    improvements.max_issues_per_review = 10;
    improvements.max_open_fix_prs = 10;
    let task = assess(&mut w);
    let script = agent(&w, "approve_untouched", Some(&findings(10)));
    assert_eq!(w.work(&script), AttemptState::Valid);
    pass(&mut w.orchestrator, Timestamp::now());
    let source = source_pull(&w, &task);
    merge_as_person(&w, "org/role", source.number);
    // Admitted, and the running fixes' issues confirmed, by passes more than half an hour ahead:
    // the confirmations are too far ahead to count for a result arriving now.
    for minute in 40..47 {
        pass(&mut w.orchestrator, later(minute));
    }
    let tasks = fix_tasks(&w, &task);
    assert_eq!(tasks.len(), 10);
    assert!(tasks.iter().all(Option::is_some), "{tasks:?}");
    // One fix's accepted result waits for its issue's confirmation.
    let script = fix_agent(&w, "fix.sh");
    assert_eq!(w.work(&script), AttemptState::Valid);
    let rows = rows(&w, &task);
    let state = |row: &ImprovementIssue| {
        w.orchestrator
            .db
            .get_task(row.fix_task_id.as_ref().unwrap())
            .unwrap()
            .state
    };
    let (waiting, running): (Vec<_>, Vec<_>) = rows
        .iter()
        .partition(|row| state(row) == TaskState::WaitingToRetry);
    assert_eq!(waiting.len(), 1);
    // Eight of the others' issues can no longer be read; the last running one, after them in
    // row order, is healthy.
    let (failing, healthy) = running.split_at(8);
    for row in failing {
        w.forge
            .deny_issue_reads("org/role", row.issue_number.unwrap());
    }
    let now = Timestamp::now();
    // The waiting result goes first, then the least recently attempted.
    let errors = confirm_with_errors(&w, now);
    assert_eq!(errors.len(), 7, "{errors:?}");
    assert!(confirmed(&w, waiting[0], now));
    assert!(!confirmed(&w, healthy[0], now));
    // Failed reads back off, so the next pass reaches the issues not tried yet.
    let errors = confirm_with_errors(&w, now + SignedDuration::from_secs(1));
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(confirmed(&w, healthy[0], now));
    for row in failing {
        let attempt = w
            .orchestrator
            .db
            .fix_confirmation_attempt(&row.finding_id)
            .unwrap()
            .unwrap();
        assert_eq!(attempt.failures, 1);
        assert!(attempt.error.unwrap().contains("inaccessible"));
        assert!(attempt.next_at.unwrap() > attempt.at);
        assert!(!confirmed(&w, row, now));
    }
    // Nothing is due while the failing ones back off and the others are fresh.
    let errors = confirm_with_errors(&w, now + SignedDuration::from_secs(2));
    assert!(errors.is_empty(), "{errors:?}");
    // Once the backoff is over they are tried again, and back off longer.
    let errors = confirm_with_errors(&w, now + SignedDuration::from_mins(2));
    assert_eq!(errors.len(), 8, "{errors:?}");
    let attempt = w
        .orchestrator
        .db
        .fix_confirmation_attempt(&failing[0].finding_id)
        .unwrap()
        .unwrap();
    assert_eq!(attempt.failures, 2);
    assert!(attempt.next_at.unwrap() >= attempt.at + SignedDuration::from_mins(2));
}

#[test]
fn a_fix_whose_issue_cannot_be_confirmed_for_hours_needs_a_person() {
    let mut w = World::new();
    let task = landed(&mut w, ONE_FINDING);
    w.orchestrator.tick_at(later(10)).unwrap();
    let fix = fix_tasks(&w, &task)[0].clone().unwrap();
    let script = fix_agent(&w, "fix.sh");
    assert_eq!(w.work(&script), AttemptState::Valid);
    let number = rows(&w, &task)[0].issue_number.unwrap();
    w.forge.deny_issue_reads("org/role", number);
    let state = |w: &World| w.orchestrator.db.get_task(&fix.id).unwrap().state;
    let started = later(11);
    for minutes in [0, 30, 90, 170] {
        let at = started + SignedDuration::from_mins(minutes);
        assert_eq!(confirm_with_errors(&w, at).len(), 1);
        w.orchestrator.tick_at(at).unwrap();
        assert_eq!(state(&w), TaskState::WaitingToRetry);
    }
    assert!(events_of(&w, &fix, "fix.confirmation_escalated").is_empty());
    // Three hours after the first failed read, the fix needs a person, with why.
    w.orchestrator
        .tick_at(started + SignedDuration::from_mins(181))
        .unwrap();
    assert_eq!(state(&w), TaskState::NeedsHuman);
    let escalated = events_of(&w, &fix, "fix.confirmation_escalated");
    assert_eq!(escalated.len(), 1);
    let reason = escalated[0].payload["reason"].as_str().unwrap();
    assert!(reason.contains(&format!("issue #{number}")), "{reason}");
    assert!(reason.contains("inaccessible"), "{reason}");
    let needs_human = events_of(&w, &fix, "task.needs_human");
    assert_eq!(needs_human.last().unwrap().payload["reason"], reason);
    assert!(
        w.orchestrator
            .db
            .list_merge_requests(&fix.id)
            .unwrap()
            .is_empty()
    );
    // Its accepted result still waits to be published: it keeps its slot.
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 1);
}

#[test]
fn a_confirmation_that_succeeds_again_ends_the_run_of_failures() {
    let mut w = World::new();
    let task = landed(&mut w, ONE_FINDING);
    w.orchestrator.tick_at(later(10)).unwrap();
    let fix = fix_tasks(&w, &task)[0].clone().unwrap();
    let script = fix_agent(&w, "fix.sh");
    assert_eq!(w.work(&script), AttemptState::Valid);
    let row = rows(&w, &task)[0].clone();
    let number = row.issue_number.unwrap();
    w.forge.deny_issue_reads("org/role", number);
    assert_eq!(confirm_with_errors(&w, later(-170)).len(), 1);
    // The forge recovers: the confirmation ends the run of failures, and the result publishes.
    w.forge.allow_issue_reads("org/role", number);
    assert!(confirm_with_errors(&w, Timestamp::now()).is_empty());
    let attempt = w
        .orchestrator
        .db
        .fix_confirmation_attempt(&row.finding_id)
        .unwrap()
        .unwrap();
    assert_eq!(attempt.failures, 0);
    assert!(attempt.failing_since.is_none());
    w.orchestrator.tick_at(later(15)).unwrap();
    assert!(events_of(&w, &fix, "fix.confirmation_escalated").is_empty());
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::AwaitingReview
    );
}

#[test]
fn retrying_a_fix_publication_waits_for_its_issue_like_its_first_delivery() {
    let mut w = World::new();
    let task = landed(&mut w, ONE_FINDING);
    w.orchestrator.tick_at(later(10)).unwrap();
    let fix = fix_tasks(&w, &task)[0].clone().unwrap();
    let script = fix_agent(&w, "fix.sh");
    assert_eq!(w.work(&script), AttemptState::Valid);
    let state = |w: &World| w.orchestrator.db.get_task(&fix.id).unwrap().state;
    assert_eq!(state(&w), TaskState::WaitingToRetry);
    // The issue is closed while the result waits; a person retries the publication before the
    // reporting job saw it.
    let number = rows(&w, &task)[0].issue_number.unwrap();
    w.forge.close_issue("org/role", number).unwrap();
    let requests = w.forge.issue_requests();
    w.orchestrator
        .retry_publication(&fix.id, "operator")
        .unwrap();
    // Without a fresh confirmation the result waits again, and the controller reads no issue.
    assert_eq!(state(&w), TaskState::WaitingToRetry);
    assert_eq!(w.forge.issue_requests(), requests);
    assert_eq!(events_of(&w, &fix, "fix.confirmation_awaited").len(), 2);
    let no_pr = |w: &World| {
        assert!(
            w.orchestrator
                .db
                .list_merge_requests(&fix.id)
                .unwrap()
                .is_empty()
        );
        assert!(
            w.forge
                .proposals_for_branch("org/role", &format!("artidezi/{}", fix.id))
                .unwrap()
                .is_empty()
        );
    };
    no_pr(&w);
    // The reporting job sees the closure: the next retry retires the fix instead.
    confirm(&w, Timestamp::now());
    assert_eq!(rows(&w, &task)[0].state, ImprovementIssueState::Closed);
    w.orchestrator
        .retry_publication(&fix.id, "operator")
        .unwrap();
    assert_eq!(state(&w), TaskState::Closed);
    assert_eq!(events_of(&w, &fix, "fix.retired").len(), 1);
    no_pr(&w);
}

#[test]
fn retrying_an_escalated_fix_confirms_its_issue_first_and_gives_it_another_interval() {
    let mut w = World::new();
    let task = landed(&mut w, ONE_FINDING);
    w.orchestrator.tick_at(later(10)).unwrap();
    let fix = fix_tasks(&w, &task)[0].clone().unwrap();
    let script = unchanged_agent(&w, "approve_untouched");
    assert_eq!(w.work(&script), AttemptState::Valid);
    let number = rows(&w, &task)[0].issue_number.unwrap();
    w.forge.deny_issue_reads("org/role", number);
    let state = |w: &World| w.orchestrator.db.get_task(&fix.id).unwrap().state;
    assert_eq!(confirm_with_errors(&w, later(-200)).len(), 1);
    w.orchestrator.tick_at(later(1)).unwrap();
    assert_eq!(state(&w), TaskState::NeedsHuman);
    // A person retries: the "no longer applies" result waits for a confirmation again, and the
    // reads that failed before do not hand it straight back.
    w.orchestrator
        .retry_publication(&fix.id, "operator")
        .unwrap();
    assert_eq!(state(&w), TaskState::WaitingToRetry);
    w.orchestrator.tick_at(later(2)).unwrap();
    assert_eq!(state(&w), TaskState::WaitingToRetry);
    assert_eq!(events_of(&w, &fix, "fix.confirmation_escalated").len(), 1);
    // Once the issue can be read again, the result is delivered.
    w.forge.allow_issue_reads("org/role", number);
    confirm(&w, Timestamp::now());
    w.orchestrator.tick_at(later(3)).unwrap();
    assert_eq!(state(&w), TaskState::Done);
    assert!(rows(&w, &task)[0].close_comment.is_some());
}

/// A fix whose PR was created but whose creation response was lost; returns the fix task and
/// the PR's number.
fn lost_fix_creation(w: &mut World, task: &Task) -> (Task, u64) {
    w.orchestrator.tick_at(later(10)).unwrap();
    w.forge.lose_next_create_response("org/role");
    let fix = {
        let script = fix_agent(w, "fix.sh");
        work_fix(w, &script)
    };
    assert_eq!(fix.state, TaskState::WaitingToRetry);
    assert!(
        w.orchestrator
            .db
            .list_merge_requests(&fix.id)
            .unwrap()
            .is_empty()
    );
    let pulls = w
        .forge
        .proposals_for_branch("org/role", &format!("artidezi/{}", fix.id))
        .unwrap();
    assert_eq!(pulls.len(), 1);
    assert_eq!(fix_tasks(w, task)[0].as_ref().unwrap().id, fix.id);
    (fix, pulls[0].number)
}

#[test]
fn a_lost_fix_pr_creation_found_merged_records_the_fix() {
    let mut w = World::new();
    let task = landed(&mut w, ONE_FINDING);
    let (fix, number) = lost_fix_creation(&mut w, &task);
    // A person merges the PR before the delivery retry; the issue stays open, as it does for a
    // PR into a branch whose merges do not close issues.
    merge_as_person(&w, "org/role", number);
    let issue = rows(&w, &task)[0].issue_number.unwrap();
    assert!(issue_open(&w, issue));
    confirm(&w, Timestamp::now());
    let report = w.orchestrator.tick_at(later(20)).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::Done
    );
    let mrs = w.orchestrator.db.list_merge_requests(&fix.id).unwrap();
    assert_eq!(mrs.len(), 1);
    assert_eq!(mrs[0].number, number);
    assert_eq!(mrs[0].state, MergeRequestState::Merged);
    assert_eq!(events_of(&w, &fix, "fix.publication_recovered").len(), 1);
    let row = rows(&w, &task)[0].clone();
    assert!(row.fixed);
    assert!(row.close_comment.is_some());
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 0);
    // Nothing was published again, and the reporting job closes the issue.
    assert_eq!(
        w.forge
            .proposals_for_branch("org/role", &format!("artidezi/{}", fix.id))
            .unwrap()
            .len(),
        1
    );
    let report = pass(&mut w.orchestrator, later(30));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(!issue_open(&w, issue));
    assert_eq!(rows(&w, &task)[0].state, ImprovementIssueState::Closed);
}

#[test]
fn a_lost_fix_pr_creation_found_closed_declines_the_fix() {
    let mut w = World::new();
    let task = landed(&mut w, ONE_FINDING);
    let (fix, number) = lost_fix_creation(&mut w, &task);
    w.forge.close_as_person("org/role", number);
    confirm(&w, Timestamp::now());
    let report = w.orchestrator.tick_at(later(20)).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::Closed
    );
    let mrs = w.orchestrator.db.list_merge_requests(&fix.id).unwrap();
    assert_eq!(mrs.len(), 1);
    assert_eq!(mrs[0].state, MergeRequestState::Closed);
    assert_eq!(events_of(&w, &fix, "fix.publication_recovered").len(), 1);
    let row = rows(&w, &task)[0].clone();
    assert!(row.declined);
    assert!(!row.fixed);
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 0);
    let pulls = w
        .forge
        .proposals_for_branch("org/role", &format!("artidezi/{}", fix.id))
        .unwrap();
    assert_eq!(pulls.len(), 1);
    assert_eq!(pulls[0].state, RemoteState::Closed);
    // The declined fix can be tried again.
    w.orchestrator
        .try_fix_again(&row.finding_id, "operator")
        .unwrap();
}

/// Another instance than the fake forge's, with the same bot login.
const OTHER_INSTANCE: &str = "https://forge.example.org/api/v1";

/// The fake forge's pull request reads and branch listings so far.
fn pull_request_reads(w: &World) -> (u64, u64) {
    (w.forge.merge_request_reads(), w.forge.branch_listings())
}

/// Whether a row notes that it was left for its instance.
fn left_for_instance(row: &ImprovementIssue) -> bool {
    row.observation
        .as_deref()
        .is_some_and(|note| note.contains("another forge instance"))
}

#[test]
fn the_delivery_gate_waits_for_its_instance() {
    let mut w = World::new();
    let task = reported(&mut w, ONE_FINDING);
    let source = source_pull(&w, &task);
    merge_as_person(&w, "org/role", source.number);
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    repoint(&mut w, OTHER_INSTANCE);
    // The source's number names another pull request there: nothing is read, the gate stays
    // unsettled and the row notes why.
    let reads = pull_request_reads(&w);
    let errors = w
        .orchestrator
        .report_improvement_issues_at(later(5))
        .unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(pull_request_reads(&w), reads);
    assert_eq!(gates(&w, &task), vec![None]);
    assert!(events_of(&w, &task, "improvement.delivery_settled").is_empty());
    let row = rows(&w, &task)[0].clone();
    assert_eq!(row.state, ImprovementIssueState::Open);
    assert!(left_for_instance(&row), "{row:?}");

    repoint(&mut w, &original);
    let errors = w
        .orchestrator
        .report_improvement_issues_at(later(20))
        .unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(gates(&w, &task), vec![Some(FixGate::Landed)]);
}

#[test]
fn fix_pr_reconciliation_and_revisions_wait_for_their_instance() {
    let mut w = World::new();
    let (task, fix, mr, _) = published_fix(&mut w);
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    repoint(&mut w, OTHER_INSTANCE);
    merge_as_person(&w, "org/role", mr.number);
    let reads = pull_request_reads(&w);
    let report = w.orchestrator.tick_at(later(20)).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    // The PR's number names another pull request there: nothing is read, and the task, its PR
    // and its row stay as they are.
    assert_eq!(pull_request_reads(&w), reads);
    let state = |w: &World| w.orchestrator.db.get_task(&fix.id).unwrap().state;
    assert_eq!(state(&w), TaskState::AwaitingReview);
    assert_eq!(
        w.orchestrator.db.list_merge_requests(&fix.id).unwrap()[0].state,
        MergeRequestState::Open
    );
    assert!(!rows(&w, &task)[0].fixed);
    assert!(events_of(&w, &task, "fix.merged").is_empty());
    // A person's revision is refused, before anything changes.
    let attempts = w.orchestrator.db.list_attempts(&fix.id).unwrap().len();
    let error = w
        .orchestrator
        .request_revision(&fix.id, "Keep the option documented.", "operator")
        .unwrap_err();
    assert!(
        error.to_string().contains("another forge instance"),
        "{error}"
    );
    assert_eq!(
        w.orchestrator.db.list_attempts(&fix.id).unwrap().len(),
        attempts
    );
    assert_eq!(state(&w), TaskState::AwaitingReview);

    repoint(&mut w, &original);
    let report = w.orchestrator.tick_at(later(30)).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(state(&w), TaskState::Done);
    assert!(rows(&w, &task)[0].fixed);
}

#[test]
fn the_pr_of_a_closed_fix_is_observed_only_on_its_instance() {
    let mut w = World::new();
    let (task, fix, mr, _) = published_fix(&mut w);
    w.orchestrator.close_task(&fix.id, "operator").unwrap();
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    repoint(&mut w, OTHER_INSTANCE);
    merge_as_person(&w, "org/role", mr.number);
    let reads = pull_request_reads(&w);
    let report = w.orchestrator.tick_at(later(20)).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(pull_request_reads(&w), reads);
    assert_eq!(
        w.orchestrator.db.list_merge_requests(&fix.id).unwrap()[0].state,
        MergeRequestState::Open
    );
    assert!(!rows(&w, &task)[0].fixed);
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 1);

    repoint(&mut w, &original);
    let report = w.orchestrator.tick_at(later(30)).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(rows(&w, &task)[0].fixed);
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 0);
}

#[test]
fn retiring_a_fix_and_recovering_its_publication_wait_for_its_instance() {
    let mut w = World::new();
    let task = landed(&mut w, ONE_FINDING);
    pass(&mut w.orchestrator, later(10));
    w.forge.lose_next_create_response("org/role");
    let fix = {
        let script = fix_agent(&w, "fix.sh");
        work_fix(&mut w, &script)
    };
    assert_eq!(fix.state, TaskState::WaitingToRetry);
    let number = rows(&w, &task)[0].issue_number.unwrap();
    w.forge.close_issue("org/role", number).unwrap();
    let errors = w
        .orchestrator
        .report_improvement_issues_at(later(30))
        .unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(rows(&w, &task)[0].state, ImprovementIssueState::Closed);

    // The row ended, but its fix's branch and PR are on the fix's instance: neither the lost
    // creation is looked up nor the PR closed, and the task keeps waiting.
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    repoint(&mut w, OTHER_INSTANCE);
    let reads = pull_request_reads(&w);
    for minutes in [60, 70] {
        let report = w.orchestrator.tick_at(later(minutes)).unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }
    assert_eq!(pull_request_reads(&w), reads);
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::WaitingToRetry
    );
    for kind in [
        "fix.publication_recovered",
        "fix.retired",
        "fix.close_planned",
    ] {
        assert!(events_of(&w, &fix, kind).is_empty(), "{kind}");
    }
    let row = rows(&w, &task)[0].clone();
    assert_eq!(row.state, ImprovementIssueState::Closed);
    assert!(left_for_instance(&row), "{row:?}");
    let branch = format!("artidezi/{}", fix.id);
    let pulls = w.forge.proposals_for_branch("org/role", &branch).unwrap();
    assert_eq!(pulls[0].state, RemoteState::Open);

    repoint(&mut w, &original);
    for minutes in [80, 90] {
        let report = w.orchestrator.tick_at(later(minutes)).unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::Closed
    );
    let pulls = w.forge.proposals_for_branch("org/role", &branch).unwrap();
    assert_eq!(pulls[0].state, RemoteState::Closed);
    assert_eq!(events_of(&w, &fix, "fix.publication_recovered").len(), 1);
}

#[test]
fn a_fix_result_waits_for_its_instance_and_is_not_retried_there() {
    let mut w = World::new();
    let task = landed(&mut w, ONE_FINDING);
    w.orchestrator.tick_at(later(10)).unwrap();
    let fix = fix_tasks(&w, &task)[0].clone().unwrap();
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    repoint(&mut w, OTHER_INSTANCE);
    let reads = pull_request_reads(&w);
    let script = fix_agent(&w, "fix.sh");
    assert_eq!(w.work(&script), AttemptState::Valid);
    // The result waits, as for a confirmation the reporter gives only on the fix's instance.
    let state = |w: &World| w.orchestrator.db.get_task(&fix.id).unwrap().state;
    assert_eq!(state(&w), TaskState::WaitingToRetry);
    assert_eq!(events_of(&w, &fix, "fix.confirmation_awaited").len(), 1);
    // A person's retry is refused before anything changes.
    let events = w.orchestrator.db.list_events(&fix.id).unwrap().len();
    let error = w
        .orchestrator
        .retry_publication(&fix.id, "operator")
        .unwrap_err();
    assert!(
        error.to_string().contains("another forge instance"),
        "{error}"
    );
    assert_eq!(
        w.orchestrator.db.list_events(&fix.id).unwrap().len(),
        events
    );
    // Neither maintenance nor the reporter acts on it there.
    confirm(&w, Timestamp::now());
    let report = w.orchestrator.tick_at(later(11)).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(state(&w), TaskState::WaitingToRetry);
    assert_eq!(
        w.orchestrator.db.list_events(&fix.id).unwrap().len(),
        events
    );
    assert_eq!(pull_request_reads(&w), reads);
    assert!(
        w.orchestrator
            .db
            .list_merge_requests(&fix.id)
            .unwrap()
            .is_empty()
    );

    repoint(&mut w, &original);
    confirm(&w, Timestamp::now());
    w.orchestrator.tick_at(later(12)).unwrap();
    assert_eq!(state(&w), TaskState::AwaitingReview);
}

#[test]
fn a_fix_is_not_tried_again_on_another_instance() {
    let mut w = World::new();
    let (task, _, mr, _) = published_fix(&mut w);
    let finding = rows(&w, &task)[0].finding_id.clone();
    w.forge.close_as_person("org/role", mr.number);
    pass(&mut w.orchestrator, later(20));
    assert!(rows(&w, &task)[0].declined);
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    repoint(&mut w, OTHER_INSTANCE);
    let error = w
        .orchestrator
        .try_fix_again(&finding, "operator")
        .unwrap_err();
    assert!(
        error.to_string().contains("another forge instance"),
        "{error}"
    );
    assert!(rows(&w, &task)[0].declined);
    assert!(events_of(&w, &task, "fix.retry_requested").is_empty());
    repoint(&mut w, &original);
    let row = w.orchestrator.try_fix_again(&finding, "operator").unwrap();
    assert!(!row.declined);
}

#[test]
fn a_fix_branch_cleanup_retry_waits_for_its_instance() {
    let mut w = World::new();
    let fix = github_fix_merged_by_person(&mut w);
    // A transient Git failure queues the cleanup's retry.
    let repo = w.forge.ensure_repository("org/role").unwrap();
    let lock = repo
        .path()
        .join(format!("refs/heads/artidezi/{}.lock", fix.id));
    std::fs::write(&lock, "held by another git operation").unwrap();
    assert_eq!(
        w.orchestrator.reconcile_task(&fix.id).unwrap(),
        TaskState::Done
    );
    let cleanup_events = |w: &World| {
        w.orchestrator
            .db
            .list_events(&fix.id)
            .unwrap()
            .into_iter()
            .filter(|event| event.kind.starts_with("merge_request.branch_delete"))
            .count()
    };
    let before = cleanup_events(&w);
    assert_eq!(
        events_of(&w, &fix, "merge_request.branch_delete_retry_scheduled").len(),
        1
    );
    std::fs::remove_file(&lock).unwrap();
    // On another instance the retry is not tried, and stays queued behind other cleanups: it
    // never takes up a pass's batch while it waits.
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    repoint(&mut w, OTHER_INSTANCE);
    w.orchestrator.tick_at(later(3)).unwrap();
    assert_eq!(cleanup_events(&w), before);
    let due = |w: &World, at| w.orchestrator.db.due_branch_cleanups(at, 16).unwrap().len();
    assert_eq!(due(&w, later(3)), 0);
    assert_eq!(due(&w, later(9)), 1);
    repoint(&mut w, &original);
    w.orchestrator.tick_at(later(9)).unwrap();
    assert_eq!(events_of(&w, &fix, "merge_request.branch_deleted").len(), 1);
}

#[test]
fn confirmation_reads_that_time_out_back_off_and_escalate() {
    let mut w = World::new();
    let task = landed(&mut w, ONE_FINDING);
    w.orchestrator.tick_at(later(10)).unwrap();
    let fix = fix_tasks(&w, &task)[0].clone().unwrap();
    let script = unchanged_agent(&w, "approve_untouched");
    assert_eq!(w.work(&script), AttemptState::Valid);
    let row = rows(&w, &task)[0].clone();
    w.orchestrator.improvement_reporting_deadline = std::time::Duration::from_millis(20);
    w.forge
        .delay_issue_requests(std::time::Duration::from_millis(200));
    let start = Timestamp::now();
    for minutes in [0, 90, 181] {
        let at = start + SignedDuration::from_mins(minutes);
        let errors = confirm_with_errors(&w, at);
        assert!(
            errors.iter().any(|error| error.contains("deadline")),
            "{errors:?}"
        );
        w.orchestrator.tick_at(at).unwrap();
    }
    let failed = w
        .orchestrator
        .db
        .fix_confirmation_attempt(&row.finding_id)
        .unwrap()
        .unwrap();
    assert_eq!(failed.failures, 3);
    assert!(failed.next_at.unwrap() > failed.at);
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::NeedsHuman,
        "three hours of request timeouts must escalate"
    );
}

#[test]
fn a_retry_long_after_an_escalation_gets_a_fresh_confirmation_interval() {
    let mut w = World::new();
    let task = landed(&mut w, ONE_FINDING);
    w.orchestrator.tick_at(later(10)).unwrap();
    let fix = fix_tasks(&w, &task)[0].clone().unwrap();
    let script = unchanged_agent(&w, "approve_untouched");
    assert_eq!(w.work(&script), AttemptState::Valid);
    let number = rows(&w, &task)[0].issue_number.unwrap();
    w.forge.deny_issue_reads("org/role", number);
    let state = |w: &World| w.orchestrator.db.get_task(&fix.id).unwrap().state;
    assert_eq!(confirm_with_errors(&w, later(-500)).len(), 1);
    w.orchestrator.tick_at(Timestamp::now()).unwrap();
    assert_eq!(state(&w), TaskState::NeedsHuman);
    // The escalation happened four hours before a person comes back to retry.
    rusqlite::Connection::open(w.root.join("data/artidezi.sqlite"))
        .unwrap()
        .execute(
            "UPDATE events SET at = ?1 WHERE task_id = ?2 AND kind = 'fix.confirmation_escalated'",
            (
                (Timestamp::now() - SignedDuration::from_hours(4)).to_string(),
                &fix.id,
            ),
        )
        .unwrap();
    w.orchestrator
        .retry_publication(&fix.id, "operator")
        .unwrap();
    assert_eq!(state(&w), TaskState::WaitingToRetry);
    w.orchestrator
        .tick_at(Timestamp::now() + SignedDuration::from_secs(31))
        .unwrap();
    assert_eq!(state(&w), TaskState::WaitingToRetry);
    assert_eq!(events_of(&w, &fix, "fix.confirmation_escalated").len(), 1);
}

#[test]
fn a_fix_revision_waits_for_its_context_repositorys_instance() {
    let mut w = World::new();
    // The read-only playbook is on a forge of its own.
    let mut config = w.orchestrator.config.clone();
    config
        .forges
        .insert("context".into(), config.forges["fake"].clone());
    config
        .projects
        .get_mut("roles")
        .unwrap()
        .repositories
        .get_mut("playbook")
        .unwrap()
        .forge = "context".into();
    let mut forges: BTreeMap<String, Box<dyn ForgeAdapter>> = BTreeMap::new();
    forges.insert("fake".into(), Box::new(w.forge()));
    forges.insert("context".into(), Box::new(w.forge()));
    w.orchestrator = Orchestrator::open(config, &w.root.join("data"), forges).unwrap();
    let (_, fix, _, _) = published_fix(&mut w);
    let attempts = w.orchestrator.db.list_attempts(&fix.id).unwrap().len();
    let set_context = |w: &mut World, url: &str| {
        w.orchestrator
            .config
            .forges
            .get_mut("context")
            .unwrap()
            .api_base_url = url.into();
    };
    let original = w.orchestrator.config.forges["context"].api_base_url.clone();
    set_context(&mut w, OTHER_INSTANCE);
    // Only the context repository moved; a read of it would fail.
    w.forge.fail_next_branch_head("org/playbook");
    let error = w
        .orchestrator
        .request_revision(&fix.id, "Please revise.", "operator")
        .unwrap_err();
    assert!(
        error.to_string().contains("another forge instance"),
        "{error}"
    );
    let after = w.orchestrator.db.get_task(&fix.id).unwrap();
    assert_eq!(after.state, fix.state);
    assert_eq!(
        w.orchestrator.db.list_attempts(&fix.id).unwrap().len(),
        attempts
    );
    // The armed failure was never reached: it is the next read once the forge points back.
    set_context(&mut w, &original);
    let error = w
        .orchestrator
        .request_revision(&fix.id, "Please revise.", "operator")
        .unwrap_err();
    assert!(error.to_string().contains("simulated"), "{error}");
}

#[test]
fn a_lost_fix_attempt_waits_for_its_instance() {
    let mut w = World::new();
    let assessment = landed(&mut w, ONE_FINDING);
    w.orchestrator.tick_at(later(10)).unwrap();
    let fix = fix_tasks(&w, &assessment)[0].clone().unwrap();
    let work = w
        .orchestrator
        .lease("personal", "lost-worker", SignedDuration::from_secs(120))
        .unwrap()
        .unwrap();
    assert_eq!(work.attempt.task_id, fix.id);
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    repoint(&mut w, OTHER_INSTANCE);
    let expired = Timestamp::now() + SignedDuration::from_secs(121);
    let observed = |w: &World| {
        (
            w.orchestrator.db.get_task(&fix.id).unwrap().state,
            w.orchestrator.db.list_attempts(&fix.id).unwrap().len(),
            w.orchestrator.db.list_events(&fix.id).unwrap().len(),
        )
    };
    let before = observed(&w);
    for _ in 0..2 {
        w.orchestrator
            .state_access()
            .recover_expired_at(expired)
            .unwrap();
        let after = observed(&w);
        assert_eq!(
            (after.0, after.1),
            (before.0, before.1),
            "a lost fix on another instance is neither retried nor escalated"
        );
    }
    // Its recovery goes on once the forge points back.
    repoint(&mut w, &original);
    w.orchestrator
        .state_access()
        .recover_expired_at(expired)
        .unwrap();
    let after = observed(&w);
    assert_ne!((after.0, after.1), (before.0, before.1));
}

#[test]
fn a_restart_holds_an_undelivered_fix_for_its_instance() {
    let mut w = World::new();
    let (_, fix, _, _) = published_fix(&mut w);
    // A crash after a result was accepted, before the task's state was saved.
    w.orchestrator
        .db
        .set_task_state(&fix.id, TaskState::Working, "test")
        .unwrap();
    repoint(&mut w, OTHER_INSTANCE);
    let mut forges: BTreeMap<String, Box<dyn ForgeAdapter>> = BTreeMap::new();
    forges.insert("fake".into(), Box::new(w.forge()));
    w.orchestrator =
        Orchestrator::open(w.orchestrator.config.clone(), &w.root.join("data"), forges).unwrap();
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::WaitingToRetry
    );
    assert_eq!(events_of(&w, &fix, "fix.confirmation_awaited").len(), 1);
    assert!(events_of(&w, &fix, "delivery.retry_scheduled").is_empty());
    assert!(events_of(&w, &fix, "task.needs_human").is_empty());
}

#[test]
fn a_fix_keeps_its_authority_when_only_the_bot_logins_case_changes() {
    let mut w = World::new();
    let (_, fix, _, _) = published_fix(&mut w);
    let bot = &mut w
        .orchestrator
        .config
        .forges
        .get_mut("fake")
        .unwrap()
        .bot_login;
    *bot = bot.to_ascii_uppercase();
    w.orchestrator
        .request_revision(&fix.id, "Please revise the explanation.", "operator")
        .unwrap();
}

#[test]
fn a_fix_branch_cleanup_accepts_a_bot_login_case_change() {
    let mut w = World::new();
    let fix = github_fix_merged_by_person(&mut w);
    let bot = &mut w
        .orchestrator
        .config
        .forges
        .get_mut("fake")
        .unwrap()
        .bot_login;
    *bot = bot.to_ascii_uppercase();
    assert_eq!(
        w.orchestrator.reconcile_task(&fix.id).unwrap(),
        TaskState::Done
    );
    let skipped = events_of(&w, &fix, "merge_request.branch_delete_skipped");
    assert!(skipped.is_empty(), "{skipped:?}");
    assert_eq!(events_of(&w, &fix, "merge_request.branch_deleted").len(), 1);
}

#[test]
fn a_failed_fix_result_waits_for_its_instance() {
    let mut w = World::new();
    let assessment = landed(&mut w, ONE_FINDING);
    w.orchestrator.tick_at(later(10)).unwrap();
    let fix = fix_tasks(&w, &assessment)[0].clone().unwrap();
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    repoint(&mut w, OTHER_INSTANCE);
    let script = unchanged_agent(&w, "failed");
    assert_eq!(w.work(&script), AttemptState::Valid);
    let state = |w: &World| w.orchestrator.db.get_task(&fix.id).unwrap().state;
    assert_eq!(state(&w), TaskState::WaitingToRetry);
    assert_eq!(events_of(&w, &fix, "fix.confirmation_awaited").len(), 1);
    w.orchestrator.tick_at(later(20)).unwrap();
    assert_eq!(state(&w), TaskState::WaitingToRetry);
    // Once the forge points back, the result goes to a person like on its own instance.
    repoint(&mut w, &original);
    w.orchestrator.tick_at(later(30)).unwrap();
    assert_eq!(state(&w), TaskState::NeedsHuman);
}

#[test]
fn a_rejected_fix_result_waits_for_its_instance() {
    let mut w = World::new();
    let assessment = landed(&mut w, ONE_FINDING);
    w.orchestrator.tick_at(later(10)).unwrap();
    let fix = fix_tasks(&w, &assessment)[0].clone().unwrap();
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    repoint(&mut w, OTHER_INSTANCE);
    let script = w.script(
        "fix-unreadable.sh",
        "echo '{\"schema_version\":1}' > \"$ARTIDEZI_RESULT_PATH\"\n",
    );
    assert_eq!(w.work(&script), AttemptState::Invalid);
    let state = |w: &World| w.orchestrator.db.get_task(&fix.id).unwrap().state;
    assert_eq!(state(&w), TaskState::WaitingToRetry);
    assert_eq!(events_of(&w, &fix, "fix.confirmation_awaited").len(), 1);
    w.orchestrator.tick_at(later(20)).unwrap();
    assert_eq!(state(&w), TaskState::WaitingToRetry);
    // Once the forge points back, it goes to a person like on its own instance.
    repoint(&mut w, &original);
    let before = events_of(&w, &fix, "task.state_changed").len();
    w.orchestrator.tick_at(later(30)).unwrap();
    assert_eq!(state(&w), TaskState::NeedsHuman);
    assert!(
        w.orchestrator
            .db
            .list_task_holds()
            .unwrap()
            .iter()
            .all(|(task, _)| task != &fix.id)
    );
    // In one step: startup recovers no rejected result left working by a crash.
    let moves: Vec<_> = events_of(&w, &fix, "task.state_changed")
        .into_iter()
        .skip(before)
        .map(|event| event.payload)
        .collect();
    assert_eq!(
        moves,
        [serde_json::json!({"from": "waiting_to_retry", "to": "needs_human"})]
    );
}

/// A fix whose commits fail the configured verification.
fn unverified_agent(w: &World) -> PathBuf {
    let script = std::fs::read_to_string(fix_agent(w, "fix-unverified.sh")).unwrap();
    w.script(
        "fix-unverified.sh",
        &script.replace("CHANGES.md", "OTHER.md"),
    )
}

/// A fix in a world whose verification says why it fails.
fn fix_with_explained_verification() -> (World, Task) {
    let mut w = World::with_config(&CONFIG.replace(
        "command: [test, -f, CHANGES.md]",
        "command: [sh, -c, 'test -f CHANGES.md || { echo no changelog entry >&2; exit 1; }']",
    ));
    let assessment = landed(&mut w, ONE_FINDING);
    w.orchestrator.tick_at(later(10)).unwrap();
    let fix = fix_tasks(&w, &assessment)[0].clone().unwrap();
    (w, fix)
}

#[test]
fn a_fix_whose_verification_failed_is_revised_once_with_the_output() {
    let (mut w, fix) = fix_with_explained_verification();
    let script = unverified_agent(&w);
    assert_eq!(w.work(&script), AttemptState::Invalid);
    let state = |w: &World| w.orchestrator.db.get_task(&fix.id).unwrap().state;
    assert_eq!(state(&w), TaskState::Working);
    assert_eq!(events_of(&w, &fix, "fix.verification_revision").len(), 1);
    let attempts = w.orchestrator.db.list_attempts(&fix.id).unwrap();
    assert_eq!(attempts.len(), 2);
    let job = w.orchestrator.load_job(&attempts[1]).unwrap();
    assert!(job.previous_attempt.is_some());
    let prompt =
        String::from_utf8(w.orchestrator.artifacts.get(&job.task_document).unwrap()).unwrap();
    assert!(prompt.contains("End of the output of role / changes-exist (stderr):"));
    assert!(prompt.contains("no changelog entry\n"));
    assert!(prompt.contains("ArtiDezi asked for this revision"));

    let fixed = {
        let script = fix_agent(&w, "fix-repaired.sh");
        work_fix(&mut w, &script)
    };
    assert_eq!(fixed.state, TaskState::AwaitingReview);
    assert_eq!(
        w.orchestrator
            .db
            .list_merge_requests(&fix.id)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_fix_whose_verification_fails_again_needs_a_person() {
    let (mut w, fix) = fix_with_explained_verification();
    let script = unverified_agent(&w);
    assert_eq!(w.work(&script), AttemptState::Invalid);
    assert_eq!(w.work(&script), AttemptState::Invalid);
    assert_eq!(
        w.orchestrator.db.get_task(&fix.id).unwrap().state,
        TaskState::NeedsHuman
    );
    assert_eq!(w.orchestrator.db.list_attempts(&fix.id).unwrap().len(), 2);
    assert_eq!(events_of(&w, &fix, "fix.verification_revision").len(), 1);
}

#[test]
fn an_unverified_fix_waits_for_its_instance_before_its_revision() {
    let (mut w, fix) = fix_with_explained_verification();
    let original = w.orchestrator.config.forges["fake"].api_base_url.clone();
    repoint(&mut w, OTHER_INSTANCE);
    let script = unverified_agent(&w);
    assert_eq!(w.work(&script), AttemptState::Invalid);
    let state = |w: &World| w.orchestrator.db.get_task(&fix.id).unwrap().state;
    assert_eq!(state(&w), TaskState::WaitingToRetry);
    repoint(&mut w, &original);
    w.orchestrator.tick_at(later(30)).unwrap();
    assert_eq!(state(&w), TaskState::Working);
    assert_eq!(w.orchestrator.db.list_attempts(&fix.id).unwrap().len(), 2);
    assert!(
        w.orchestrator
            .db
            .list_task_holds()
            .unwrap()
            .iter()
            .all(|(task, _)| task != &fix.id)
    );
}

/// A fix whose run failed for a transient reason while retries were off gave its slot up, and
/// another fix took it. Turning retries on runs it again only once a slot is free.
#[test]
fn an_adopted_transient_fix_failure_waits_for_a_free_slot() {
    let mut w = World::new();
    let task = landed(&mut w, FIX_FINDINGS);
    w.orchestrator
        .config
        .projects
        .get_mut("roles")
        .unwrap()
        .improvements
        .as_mut()
        .unwrap()
        .max_open_fix_prs = 1;
    crate::use_codex(&mut w, 0);
    pass(&mut w.orchestrator, later(10));
    let failed = fix_tasks(&w, &task)[0].clone().unwrap();
    assert_eq!(crate::fail_for_capacity(&mut w), AttemptState::Invalid);
    let state = |w: &World, task: &Task| w.orchestrator.db.get_task(&task.id).unwrap().state;
    assert_eq!(state(&w, &failed), TaskState::NeedsHuman);
    // The other issue's fix takes the slot.
    pass(&mut w.orchestrator, later(20));
    let other = fix_tasks(&w, &task)[1].clone().unwrap();
    assert_eq!(state(&w, &other), TaskState::Working);
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 1);

    // Retries are turned on and the controller restarts: the failed fix stays with its person,
    // without a retry used or recorded.
    w.orchestrator
        .config
        .worker_pools
        .get_mut("personal")
        .unwrap()
        .transient_failure_retries = 2;
    crate::restart(&mut w);
    pass(&mut w.orchestrator, later(30));
    assert_eq!(state(&w, &failed), TaskState::NeedsHuman);
    assert_eq!(
        w.orchestrator.db.list_attempts(&failed.id).unwrap().len(),
        1
    );
    let failed_attempt = w
        .orchestrator
        .db
        .latest_attempt(&failed.id)
        .unwrap()
        .unwrap();
    assert!(
        !w.orchestrator
            .db
            .transient_failure_recorded(&failed_attempt.id)
            .unwrap()
    );
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 1);

    // Once the slot is free, the next pass runs it again in that slot.
    w.orchestrator.close_task(&other.id, "operator").unwrap();
    pass(&mut w.orchestrator, later(40));
    assert_eq!(state(&w, &failed), TaskState::Working);
    let latest = w
        .orchestrator
        .db
        .latest_attempt(&failed.id)
        .unwrap()
        .unwrap();
    assert_eq!((latest.number, latest.state), (2, AttemptState::Queued));
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 1);
}

/// A held fix waits for a slot that a fix PR holds. When the same pass sees that PR closed, the held
/// fix takes the slot before a waiting batch does, so a steady queue never starves it.
#[test]
fn a_held_fix_takes_a_slot_released_in_the_same_pass_before_waiting_fixes() {
    let mut w = World::new();
    let task = landed(&mut w, THREE_FINDINGS);
    w.orchestrator
        .config
        .projects
        .get_mut("roles")
        .unwrap()
        .improvements
        .as_mut()
        .unwrap()
        .max_open_fix_prs = 1;
    let original = w.orchestrator.config.clone();
    crate::use_codex(&mut w, 0);
    pass(&mut w.orchestrator, later(10));
    let held = fix_tasks(&w, &task)[0].clone().unwrap();
    assert_eq!(crate::fail_for_capacity(&mut w), AttemptState::Invalid);
    let state = |w: &World, task: &Task| w.orchestrator.db.get_task(&task.id).unwrap().state;
    assert_eq!(state(&w, &held), TaskState::NeedsHuman);
    // The next issue's fix takes the slot and opens its PR; the third issue waits.
    w.orchestrator.config = original;
    pass(&mut w.orchestrator, later(20));
    let published = {
        let script = fix_agent(&w, "fix.sh");
        work_fix(&mut w, &script)
    };
    assert_eq!(published.state, TaskState::AwaitingReview);
    w.orchestrator
        .config
        .worker_pools
        .get_mut("personal")
        .unwrap()
        .transient_failure_retries = 2;
    pass(&mut w.orchestrator, later(30));
    assert_eq!(state(&w, &held), TaskState::NeedsHuman);
    assert!(fix_tasks(&w, &task)[2].is_none());

    // A person closes the PR; the pass that sees it gives its slot to the held fix.
    let mr = &w
        .orchestrator
        .db
        .list_merge_requests(&published.id)
        .unwrap()[0];
    w.forge.close_as_person("org/role", mr.number);
    pass(&mut w.orchestrator, later(40));
    assert_eq!(state(&w, &published), TaskState::Closed);
    assert_eq!(state(&w, &held), TaskState::Working);
    let latest = w.orchestrator.db.latest_attempt(&held.id).unwrap().unwrap();
    assert_eq!((latest.number, latest.state), (2, AttemptState::Queued));
    assert!(fix_tasks(&w, &task)[2].is_none());
    assert_eq!(w.orchestrator.db.fix_slots_taken("roles").unwrap(), 1);
}
