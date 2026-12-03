// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Improvement issues in the browser interface: the assessing task's Improvements panel and the
//! origin of fix tasks.

use super::*;
use artidezi_config::model::PullRequestMode;
use artidezi_store::model::*;

/// Two findings: one ArtiDezi fixes, with evidence, and one about a stale comment.
pub(super) const TWO_FINDINGS: &str = r#"{"schema_version": 1, "improvements": [
 {"kind": "new", "repository": "role", "title": "Drop the ignored legacy option <b>now</b>",
  "what": "The option has no effect since 2.0.", "why": "It misleads readers.",
  "where": [{"path": "defaults.yml", "anchor": "legacy_option", "line": 3}],
  "suggested_fix": "Remove it.", "evidence": [{"kind": "changelog", "source": "CHANGELOG.md", "note": "Removed in 2.0."}]},
 {"kind": "new", "repository": "role", "title": "Update the comment about the old default",
  "what": "The comment names the old default.", "why": "It is wrong now.",
  "where": [{"path": "defaults.yml", "anchor": "version"}], "suggested_fix": "Reword it."}]}"#;

/// An update assessed in `mode` whose findings were processed, and reported when `mode`
/// publishes. Returns the assessment.
pub(super) async fn assessed(mode: PullRequestMode, findings: &str) -> (World, Task) {
    let w = world_with_setup(Some(UiConfig::new(false)), move |o| {
        enable_improvements(o);
        let project = o.config.projects.get_mut("roles").unwrap();
        project.pull_requests.as_mut().unwrap().handlers[0].mode = mode;
    })
    .await;
    w.forge
        .clone()
        .with_issue_writes(["org/role".to_owned()].into_iter().collect());
    open_update(&w);
    let queued = {
        let mut o = w.state.orchestrator.lock().unwrap();
        list_improvement_issues(&o);
        o.scan_pull_requests(Some("roles"), true).unwrap().queued
    };
    assert_eq!(queued.len(), 1);
    let d = daemon_running(&w, "worker-secret", &assessing_script(Some(findings)));
    assert!(
        tokio::task::spawn_blocking(move || d.run_once())
            .await
            .unwrap()
            .unwrap()
    );
    let task = {
        let mut o = w.state.orchestrator.lock().unwrap();
        let now = Timestamp::now();
        let report = o.tick_at(now).unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let errors = o.report_improvement_issues_at(now).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        o.db.get_task(&queued[0]).unwrap()
    };
    (w, task)
}

pub(super) fn rows(w: &World, task: &Task) -> Vec<ImprovementIssue> {
    let o = w.state.orchestrator.lock().unwrap();
    o.db.list_improvement_issues(&task.id).unwrap()
}

/// Admits a fix task for an open fix row, as the maintenance step would after the change landed,
/// without running it.
pub(super) fn admit_fix(w: &World, row: &ImprovementIssue) -> Task {
    let o = w.state.orchestrator.lock().unwrap();
    let now = Timestamp::now();
    o.db.settle_fix_gate(&row.task_id, FixGate::Landed, serde_json::json!({}), now)
        .unwrap();
    let number = row.issue_number.unwrap();
    let context = FixContext {
        url: format!("http://fake.invalid/org/role/issues/{number}"),
        title: row.title.clone().unwrap(),
        body: "Details".into(),
        comments: vec![],
        total_comments: 0,
        foreign: None,
    };
    assert!(
        o.db.store_fix_context(&row.finding_id, &context, now)
            .unwrap()
    );
    let assessment = o.db.get_task(&row.task_id).unwrap();
    let assessed = o.db.get_attempt(&row.attempt_id).unwrap();
    let mut policy: serde_json::Value = serde_json::from_str(&assessment.policy_snapshot).unwrap();
    policy["source_pull_request"] = serde_json::Value::Null;
    policy["improvement_fix"] = serde_json::json!({
        "finding_id": row.finding_id,
        "assessment_task_id": row.task_id,
        "repository_id": row.repository_id,
        "issue_number": number,
        "issue_url": context.url,
        "issue_title": context.title,
        "label": "artidezi-improvement",
        "landed": true,
    });
    let fix = Task {
        id: format!("tsk_fix_{}", row.entry_index),
        number: 0,
        project: row.project.clone(),
        kind: TaskKind::Improvement,
        created_at: now,
        updated_at: now,
        created_by: "improvements".into(),
        instructions: format!("Fix issue #{number} in repository `role`."),
        delivery_mode: artidezi_config::model::DeliveryMode::MergeRequest,
        agent_profile: "fake".into(),
        policy_snapshot: policy.to_string(),
        policy_digest: "0".repeat(64),
        state: TaskState::Working,
        repositories: assessment.repositories.clone(),
    };
    let attempt = Attempt {
        id: format!("att_fix_{}", row.entry_index),
        task_id: fix.id.clone(),
        number: 1,
        state: AttemptState::Queued,
        created_at: now,
        updated_at: now,
        worker_pool: "personal".into(),
        job: assessed.job.clone(),
        human_feedback: None,
        not_before: Some(now + SignedDuration::from_hours(24)),
        attempt_record: None,
        result: None,
        outcome: None,
        validation_problems: vec![],
    };
    assert!(
        o.db.admit_fix_batch(&[(row.finding_id.clone(), fix.clone(), attempt, now)])
            .unwrap()
    );
    o.db.get_task(&fix.id).unwrap()
}

/// Publishes a fix PR for a fix task and lets it wait for review.
pub(super) fn publish_fix(w: &World, fix: &Task, number: u64) -> PublishedMergeRequest {
    let mut o = w.state.orchestrator.lock().unwrap();
    let mr = PublishedMergeRequest {
        task_id: fix.id.clone(),
        repository_id: "role".into(),
        forge: "fake".into(),
        number,
        url: format!("http://fake.invalid/org/role/pulls/{number}"),
        source_branch: format!("artidezi/{}", fix.id),
        head_commit: "a".repeat(40),
        state: MergeRequestState::Open,
        updated_at: Timestamp::now(),
    };
    o.db.upsert_merge_request(&mr).unwrap();
    o.db.set_task_state(&fix.id, TaskState::AwaitingReview, "orchestrator")
        .unwrap();
    mr
}

#[tokio::test(flavor = "multi_thread")]
async fn assessments_show_their_improvements_and_fix_tasks_link_back() {
    let (w, task) = assessed(PullRequestMode::Publish, TWO_FINDINGS).await;
    let issues = rows(&w, &task);
    assert_eq!(issues.len(), 2);

    assert!(
        issues
            .iter()
            .all(|row| row.state == ImprovementIssueState::Open && row.issue_number.is_some())
    );
    let cookie = login_browser(&w.base_url);
    let page = |path: &str| {
        let (status, _, body) = browser_request(&w.base_url, path, Some(&cookie), None, None);
        assert_eq!(status, 200, "{path}: {body}");
        body
    };
    let detail = page(&format!("/tasks/{}", task.number));
    let panel = detail
        .split(r#"id="improvements""#)
        .nth(1)
        .expect("an Improvements panel")
        .split("</section>")
        .next()
        .unwrap();
    assert!(panel.contains("Level: important"));
    let first = issues[0].issue_number.unwrap();
    assert!(panel.contains(&format!("org/role #{first}")));
    assert!(panel.contains(&format!("http://fake.invalid/org/role/issues/{first}")));
    // Agent text is escaped.
    assert!(panel.contains("Drop the ignored legacy option &lt;b&gt;now&lt;/b&gt;"));
    assert!(!panel.contains("<b>now</b>"));
    assert_eq!(panel.matches(">Opened</span>").count(), 2);
    assert!(panel.contains("Waiting for #1 to land"), "{panel}");
    // The panel comes after the task's published changes and before its results.
    let at = |needle: &str| detail.find(needle).unwrap();
    assert!(at(r#"id="improvements""#) < at(r#"id="results""#));
    // The activity names the new events.
    assert!(detail.contains("2 improvement findings recorded"));
    assert!(detail.contains(&format!("Improvement issue #{first} opened")));

    let fix = admit_fix(&w, &issues[0]);
    let mr = publish_fix(&w, &fix, 45);
    let detail = page(&format!("/tasks/{}", task.number));
    assert!(detail.contains("Fix PR #45"));
    assert!(detail.contains(&format!(r#"href="/tasks/{0}">Task #{0}</a>"#, fix.number)));
    // The other finding of the batch starts once admitted.
    assert!(detail.contains("Starting soon"), "{detail}");
    let fix_page = page(&format!("/tasks/{}", fix.number));
    assert!(fix_page.contains(&format!("Fixes org/role #{first}")));
    assert!(fix_page.contains(&format!(
        r#"href="/tasks/{0}#finding-{1}">Found in Task #{0}</a>"#,
        task.number, issues[0].finding_id
    )));
    assert!(fix_page.contains("Improvement</a>"));
    assert!(fix_page.contains(&format!(
        "Fix org/role #{first} (Drop the ignored legacy option"
    )));
    // Fix tasks show their origin in the task list, not as incoming changes.
    let list = page("/tasks");
    assert!(list.contains(r#"class="task-origin compact improvement""#));
    assert_eq!(list.matches("task-origin compact incoming").count(), 1);
    assert_eq!(mr.number, 45);
}

#[tokio::test(flavor = "multi_thread")]
async fn dry_runs_show_the_issues_they_would_open() {
    let (w, task) = assessed(PullRequestMode::DryRun, TWO_FINDINGS).await;
    assert!(
        rows(&w, &task)
            .iter()
            .all(|row| row.state == ImprovementIssueState::WouldOpen)
    );
    let cookie = login_browser(&w.base_url);
    let (status, _, detail) = browser_request(
        &w.base_url,
        &format!("/tasks/{}", task.number),
        Some(&cookie),
        None,
        None,
    );
    assert_eq!(status, 200);
    assert_eq!(detail.matches(">Would open</span>").count(), 2);
    assert_eq!(detail.matches("Show the issue it would open").count(), 2);
    // The controller's rendering, with its sections and evidence, but without the marker.
    assert!(detail.contains("<h3>Drop the ignored legacy option &lt;b&gt;now&lt;/b&gt;</h3>"));
    assert!(detail.contains("Why it matters"));
    assert!(detail.contains("Suggested fix"));
    assert!(detail.contains("Evidence (1 item)"));
    assert!(detail.contains("ArtiDezi will open a PR that fixes this issue once #1 lands."));
    assert!(!detail.contains("artidezi:improvement"));
    assert!(!detail.contains("&lt;details&gt;"));
}

#[tokio::test(flavor = "multi_thread")]
async fn assessments_say_why_they_have_no_improvements() {
    let (w, task) = assessed(
        PullRequestMode::Publish,
        r#"{"schema_version": 1, "improvements": []}"#,
    )
    .await;
    let cookie = login_browser(&w.base_url);
    let page = |task: &Task| {
        browser_request(
            &w.base_url,
            &format!("/tasks/{}", task.number),
            Some(&cookie),
            None,
            None,
        )
        .2
    };
    assert!(page(&task).contains("None found (level: important)"));

    // An attempt whose job could not offer findings says why.
    {
        let o = w.state.orchestrator.lock().unwrap();
        let attempt = o.db.latest_attempt(&task.id).unwrap().unwrap();
        o.db.record_event(
            Some(&task.id),
            Some(&attempt.id),
            "orchestrator",
            "improvement.not_offered",
            serde_json::json!({"reason": "the issue listing of role is out of date"}),
        )
        .unwrap();
    }
    assert!(page(&task).contains("Not offered: the issue listing of role is out of date"));
}
