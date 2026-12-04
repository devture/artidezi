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
    assessed_with(mode, findings, |_| {}).await
}

/// [`assessed`], with more setup of the project's configuration.
pub(super) async fn assessed_with(
    mode: PullRequestMode,
    findings: &str,
    setup: impl FnOnce(&mut artidezi_config::model::Project) + Send + 'static,
) -> (World, Task) {
    let w = world_with_setup(Some(UiConfig::new(false)), move |o| {
        enable_improvements(o);
        let project = o.config.projects.get_mut("roles").unwrap();
        project.pull_requests.as_mut().unwrap().handlers[0].mode = mode;
        setup(project);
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
    assert!(panel.contains(&format!(">#{first}</a>")));
    assert!(panel.contains(&format!("http://fake.invalid/org/role/issues/{first}")));
    // Agent text is escaped.
    assert!(panel.contains("Drop the ignored legacy option &lt;b&gt;now&lt;/b&gt;"));
    assert!(!panel.contains("<b>now</b>"));
    assert_eq!(panel.matches(">Waiting</span>").count(), 2);
    assert!(panel.contains("Waiting for #1 to land"), "{panel}");
    // The panel comes after the task's published changes and before its results.
    let at = |needle: &str| detail.find(needle).unwrap();
    assert!(at(r#"id="improvements""#) < at(r#"id="results""#));
    // The activity names the new events.
    assert!(detail.contains("2 improvement findings recorded"));
    assert!(detail.contains(&format!(
        r##"Improvement issue</a> <a class="text-link" href="#finding-{}">#{first}</a> opened"##,
        issues[0].finding_id
    )));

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
async fn rows_waiting_for_a_fix_slot_name_what_holds_it() {
    let (w, task) = assessed_with(PullRequestMode::Publish, TWO_FINDINGS, |project| {
        project.improvements.as_mut().unwrap().max_open_fix_prs = 1;
    })
    .await;
    let issues = rows(&w, &task);
    let (first, second) = (
        issues[0].issue_number.unwrap(),
        issues[1].issue_number.unwrap(),
    );
    let cookie = login_browser(&w.base_url);
    let page = |path: &str| {
        let (status, _, body) = browser_request(&w.base_url, path, Some(&cookie), None, None);
        assert_eq!(status, 200, "{path}: {body}");
        body
    };
    let row_of = |body: &str, finding: &str| -> String {
        body.split(&format!(r#"id="finding-{finding}""#))
            .nth(1)
            .expect("the row")
            .split("</article>")
            .next()
            .unwrap()
            .split("</section>")
            .next()
            .unwrap()
            .to_owned()
    };

    // An open fix PR holds the only slot as a fix PR.
    let fix = admit_fix(&w, &issues[0]);
    publish_fix(&w, &fix, 45);
    let detail = page(&format!("/tasks/{}", task.number));
    assert!(
        row_of(&detail, &issues[1].finding_id).contains(&format!(
            r#"Waiting for a fix slot: <a class="text-link" href="http://fake.invalid/org/role/pulls/45" target="_blank" rel="noopener noreferrer">fix PR #45</a> for #{first} is open"#
        )),
        "{detail}"
    );
    // The Activity names the issue each fix event belongs to, linked to its row.
    assert!(
        detail.contains(&format!(
            r##"Fix task started for</a> <a class="text-link" href="#finding-{}">#{first}</a>"##,
            issues[0].finding_id
        )),
        "{detail}"
    );

    // A fix task that needs a person holds it as the issue's fix, never as a fix PR.
    {
        let mut o = w.state.orchestrator.lock().unwrap();
        o.db.set_task_state(&fix.id, TaskState::NeedsHuman, "orchestrator")
            .unwrap();
    }
    let waiting = format!(
        r#"Waiting for a fix slot: <a class="text-link" href="/tasks/{}">#{first}&#39;s fix</a> needs a person"#,
        fix.number
    );
    let detail = page(&format!("/tasks/{}", task.number));
    let panel_row = row_of(&detail, &issues[1].finding_id);
    assert!(panel_row.contains(&waiting), "{panel_row}");
    let listed = page("/improvements");
    assert!(
        row_of(&listed, &issues[1].finding_id).contains(&waiting),
        "{listed}"
    );
    assert_ne!(first, second);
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

fn decline(w: &World, row: &ImprovementIssue) {
    let o = w.state.orchestrator.lock().unwrap();
    let change = FixRowChange {
        declined: Some(true),
        ..FixRowChange::event("fix.declined", serde_json::json!({}))
    };
    assert!(
        o.db.change_fix_row(&row.finding_id, None, &change, Timestamp::now())
            .unwrap()
    );
}

fn close_issue(w: &World, row: &ImprovementIssue) {
    let o = w.state.orchestrator.lock().unwrap();
    let change = ImprovementIssueChange {
        state: ImprovementIssueState::Closed,
        issue: None,
        retry_count: None,
        next_attempt_at: None,
        event: "improvement.issue_closed".into(),
        payload: serde_json::json!({"issue": row.issue_number}),
    };
    assert!(
        o.db.change_improvement_issue(
            &row.finding_id,
            ImprovementIssueState::Open,
            &change,
            Timestamp::now()
        )
        .unwrap()
    );
}

/// The rows of the Improvements page.
fn page_rows(page: &str) -> Vec<&str> {
    page.split(r#"<article class="task-row discovery-source improvement-issue"#)
        .skip(1)
        .map(|row| row.split("</article>").next().unwrap())
        .collect()
}

fn nav_count(page: &str) -> &str {
    page.split(r#"href="/improvements">"#)
        .nth(1)
        .unwrap()
        .split(r#"title="Open issues ArtiDezi opened for improvements">"#)
        .nth(1)
        .unwrap()
        .split('<')
        .next()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_improvements_page_lists_issues_by_state_within_grants() {
    let (w, task) = assessed(PullRequestMode::Publish, TWO_FINDINGS).await;
    let issues = rows(&w, &task);
    let base = w.base_url.clone();
    {
        let o = w.state.orchestrator.lock().unwrap();
        for user in [
            test_ui_user(
                "reader",
                "Reader",
                false,
                BTreeMap::from([("roles".into(), UiGrant::Read)]),
            ),
            test_ui_user("stranger", "Stranger", false, BTreeMap::new()),
        ] {
            o.db.create_ui_user(&user).unwrap();
        }
    }
    let admin = login_browser(&base);
    let reader = login_named_browser(&base, "reader", UI_PASSWORD);
    let stranger = login_named_browser(&base, "stranger", UI_PASSWORD);
    let page = |cookie: &str, path: &str| {
        let (status, _, body) = browser_request(&base, path, Some(cookie), None, None);
        assert_eq!(status, 200, "{path}: {body}");
        body
    };

    let open = page(&admin, "/improvements");
    assert_eq!(nav_count(&open), "2");
    let listed = page_rows(&open);
    assert_eq!(listed.len(), 2);
    // Newest first; each row names its issue, where it was found and why its fix waits.
    let (first, second) = (
        issues[0].issue_number.unwrap(),
        issues[1].issue_number.unwrap(),
    );
    assert!(listed[1].contains(&format!(">#{first}</a>")));
    assert!(listed[1].contains("Drop the ignored legacy option &lt;b&gt;now&lt;/b&gt;"));
    assert!(listed[1].contains(&format!(
        r#"href="/tasks/{0}#finding-{1}">Found in Task #{0}</a>"#,
        task.number, issues[0].finding_id
    )));
    assert!(listed[1].contains("Waiting for #1 to land"));
    assert!(listed[1].contains(">Waiting</span>"));
    assert!(!open.contains(">Try again</button>"));
    // Readers see the same rows; users without a grant see none.
    assert_eq!(page_rows(&page(&reader, "/improvements")).len(), 2);
    let hidden = page(&stranger, "/improvements");
    assert_eq!(nav_count(&hidden), "0");
    assert!(page_rows(&hidden).is_empty());
    assert!(!hidden.contains("legacy option"));

    // A closed issue moves to the Closed tab.
    close_issue(&w, &issues[1]);
    let open = page(&admin, "/improvements");
    assert_eq!(nav_count(&open), "1");
    assert_eq!(page_rows(&open).len(), 1);
    assert!(open.contains(r#"<span class="filter-count nonzero closed">1</span>"#));
    let closed = page(&admin, "/improvements?filter=closed");
    let listed = page_rows(&closed);
    assert_eq!(listed.len(), 1);
    assert!(listed[0].contains(&format!(">#{second}</a>")));
    assert!(listed[0].contains(">Closed</span>"));

    // Search covers titles, repositories and numbers; the project filter applies too.
    assert_eq!(page_rows(&page(&admin, "/improvements?q=LEGACY")).len(), 1);
    assert_eq!(
        page_rows(&page(&admin, &format!("/improvements?q=%23{first}"))).len(),
        1
    );
    assert_eq!(
        page_rows(&page(&admin, "/improvements?q=org%2Frole")).len(),
        1
    );
    assert!(page_rows(&page(&admin, "/improvements?project=other")).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn declined_fixes_can_be_tried_again_by_writers() {
    let (w, task) = assessed(PullRequestMode::Publish, TWO_FINDINGS).await;
    let issues = rows(&w, &task);
    let base = w.base_url.clone();
    {
        let o = w.state.orchestrator.lock().unwrap();
        o.db.create_ui_user(&test_ui_user(
            "reader",
            "Reader",
            false,
            BTreeMap::from([("roles".into(), UiGrant::Read)]),
        ))
        .unwrap();
    }
    decline(&w, &issues[0]);
    let admin = login_browser(&base);
    let reader = login_named_browser(&base, "reader", UI_PASSWORD);
    let get =
        |cookie: &str| browser_request(&base, "/improvements?q=legacy", Some(cookie), None, None).2;

    let page = get(&admin);
    let row = page_rows(&page)[0];
    assert!(row.contains(">Needs attention</span>"), "{row}");
    assert!(row.contains(">Try again</button>"));
    let action = format!(
        "/improvements/{}/try-again",
        issues[0].finding_id.replace(':', "%3A")
    );
    assert!(row.contains(&format!(r#"action="{action}""#)), "{row}");
    // Readers see the problem but not the button, and cannot post it.
    let reader_page = get(&reader);
    assert!(!reader_page.contains(">Try again</button>"));
    let csrf = page_csrf(&reader_page);
    let post = |cookie: &str, csrf: &str| {
        browser_request(
            &base,
            &action,
            Some(cookie),
            Some(&base),
            Some(&[
                ("csrf", csrf),
                ("q", "legacy"),
                ("filter", ""),
                ("project", ""),
                ("page", "1"),
            ]),
        )
    };
    assert_eq!(post(&reader, &csrf).0, 403);
    // A form without the session's token is refused.
    assert_eq!(post(&admin, "wrong").0, 403);
    let still = rows(&w, &task);
    assert!(still[0].declined);

    let (status, headers, _) = post(&admin, &page_csrf(&page));
    assert_eq!(status, 303);
    assert_eq!(
        headers["location"],
        "/improvements?project=&filter=&q=legacy&page=1"
    );
    let row = &rows(&w, &task)[0];
    assert!(!row.declined);
    assert!(row.fix_queued_at.is_some());
    let page = get(&admin);
    assert!(!page.contains(">Try again</button>"));
    assert!(page_rows(&page)[0].contains(">Waiting</span>"));
    // Trying again once more is refused, since nothing ended.
    assert_eq!(post(&admin, &page_csrf(&page)).0, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_improvements_page_shows_25_issues_per_page() {
    let improvements: Vec<_> = (1..=27)
        .map(|n| {
            serde_json::json!({"kind": "new", "repository": "role",
                "title": format!("Finding number {n:02}"), "what": "What.", "why": "Why.",
                "where": [{"path": "defaults.yml", "anchor": "option"}], "suggested_fix": "Fix it."})
        })
        .collect();
    let findings = serde_json::json!({"schema_version": 1, "improvements": improvements});
    let (w, task) = assessed_with(PullRequestMode::Publish, &findings.to_string(), |project| {
        project.improvements.as_mut().unwrap().max_issues_per_review = 30;
    })
    .await;
    assert_eq!(rows(&w, &task).len(), 27);
    // Each pass opens a few issues.
    for _ in 0..10 {
        let o = w.state.orchestrator.lock().unwrap();
        assert!(
            o.report_improvement_issues_at(Timestamp::now())
                .unwrap()
                .is_empty()
        );
    }
    assert!(rows(&w, &task).iter().all(|row| row.issue_number.is_some()));
    let cookie = login_browser(&w.base_url);
    let page = |path: &str| browser_request(&w.base_url, path, Some(&cookie), None, None).2;
    let first = page("/improvements");
    assert_eq!(page_rows(&first).len(), 25);
    assert!(first.contains("Page 1 of 2 · 27 issues"));
    assert!(
        first.contains(r#"rel="next" href="/improvements?project=&amp;filter=&amp;q=&amp;page=2""#)
    );
    let second = page("/improvements?page=2");
    assert_eq!(page_rows(&second).len(), 2);
    // The oldest findings come last.
    assert!(second.contains("Finding number 01"));
    assert!(second.contains(r#"rel="prev""#));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_fix_with_an_accepted_result_offers_retry_publication() {
    let (w, task) = assessed(PullRequestMode::Publish, TWO_FINDINGS).await;
    let issue = rows(&w, &task)[0].clone();
    let fix = admit_fix(&w, &issue);
    {
        let mut o = w.state.orchestrator.lock().unwrap();
        // The fix's accepted "no longer applies" result, as validation leaves it; its artifacts
        // do not matter to the form.
        let mut accepted = o.db.latest_attempt(&fix.id).unwrap().unwrap();
        accepted.id = "att_fix_accepted".into();
        accepted.number = 2;
        accepted.state = AttemptState::Valid;
        o.db.insert_attempt(&accepted).unwrap();
        rusqlite::Connection::open(w.root.join("data/artidezi.sqlite"))
            .unwrap()
            .execute(
                "UPDATE attempts SET outcome = 'approve_untouched' WHERE id = ?1",
                [&accepted.id],
            )
            .unwrap();
        o.db.set_task_state(&fix.id, TaskState::NeedsHuman, "orchestrator")
            .unwrap();
    }
    let cookie = login_browser(&w.base_url);
    let (status, _, detail) = browser_request(
        &w.base_url,
        &format!("/tasks/{}", fix.number),
        Some(&cookie),
        None,
        None,
    );
    assert_eq!(status, 200);
    assert!(
        detail.contains(&format!(
            "action=\"/tasks/{}/retry-publication\"",
            fix.number
        )),
        "a held fix's accepted result resumes without another worker run"
    );
    // A person can still ask the worker for a revision instead.
    assert!(detail.contains("Request revision"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_done_assessment_keeps_refreshing_while_its_improvements_can_change() {
    let (w, task) = assessed(PullRequestMode::Publish, TWO_FINDINGS).await;
    // The assessment is done, but its issue rows still wait for the change to land.
    assert_eq!(task.state, TaskState::Done);
    assert!(rows(&w, &task).iter().all(|row| row.gate.is_none()));
    let cookie = login_browser(&w.base_url);
    let page = |w: &World| {
        let (status, _, detail) = browser_request(
            &w.base_url,
            &format!("/tasks/{}", task.number),
            Some(&cookie),
            None,
            None,
        );
        assert_eq!(status, 200);
        detail
    };
    let detail = page(&w);
    assert!(detail.contains("Waiting for #1 to land"));
    assert!(detail.contains(r#"id="live-content" data-refresh="true""#));
}
