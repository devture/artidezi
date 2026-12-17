// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

use artidezi_config::model::DeliveryMode;
use artidezi_contract::common::{ArtifactRef, Outcome};
use artidezi_contract::time::{SignedDuration, Timestamp};
use artidezi_store::model::*;
use artidezi_store::{Db, StoreError, new_id};

fn artifact(c: char) -> ArtifactRef {
    ArtifactRef {
        sha256: std::iter::repeat_n(c, 64).collect(),
        size: 10,
    }
}

#[test]
fn merged_branch_cleanup_queue_is_bounded_persistent_and_never_refreshes_a_lease() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("state.sqlite");
    let mut db = Db::open(&path).unwrap();
    let t = task();
    db.insert_task(&t).unwrap();
    let now = Timestamp::now();
    for number in 1..=20 {
        db.upsert_merge_request(&PublishedMergeRequest {
            task_id: t.id.clone(),
            repository_id: format!("repo-{number:02}"),
            forge: "local".into(),
            number,
            url: format!("https://forge.invalid/proposals/{number}"),
            source_branch: format!("artidezi/{}", t.id),
            head_commit: "a".repeat(40),
            state: MergeRequestState::Merged,
            updated_at: now,
        })
        .unwrap();
    }
    assert!(
        db.due_branch_cleanups(now - SignedDuration::from_secs(1), 16)
            .unwrap()
            .is_empty()
    );
    let due = db.due_branch_cleanups(now, 16).unwrap();
    assert_eq!(due.len(), 16);
    let original = due[0].clone();
    assert_eq!(
        db.begin_branch_cleanup(&original, now).unwrap(),
        Some((original.clone(), 1))
    );
    assert!(db.begin_branch_cleanup(&original, now).unwrap().is_none());
    let mut changed = original.clone();
    changed.head_commit = "b".repeat(40);
    db.upsert_merge_request(&changed).unwrap();
    drop(db);
    let mut db = Db::open(&path).unwrap();
    assert_eq!(
        db.begin_branch_cleanup(&changed, now + SignedDuration::from_secs(60))
            .unwrap(),
        Some((original.clone(), 2))
    );
    db.finish_branch_cleanup(&original).unwrap();
    db.upsert_merge_request(&changed).unwrap();
    let later = now + SignedDuration::from_hours(24);
    assert!(db.begin_branch_cleanup(&changed, later).unwrap().is_none());
    assert_eq!(db.due_branch_cleanups(later, 100).unwrap().len(), 19);
    assert!(
        !db.due_branch_cleanups(later, 100)
            .unwrap()
            .iter()
            .any(|mr| mr.repository_id == original.repository_id)
    );
}

#[test]
fn worker_drain_cooldown_and_bounded_recovery_survive_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("state.sqlite");
    let mut db = Db::open(&path).unwrap();
    let t = task();
    db.insert_task(&t).unwrap();
    let first = attempt(&t.id, 1);
    db.insert_attempt(&first).unwrap();
    let now = Timestamp::now();
    db.lease_next_attempt(
        "personal",
        "failed-worker",
        SignedDuration::from_secs(120),
        now,
    )
    .unwrap()
    .unwrap();
    db.drain_worker("personal", "failed-worker", true, "operator")
        .unwrap();
    // Drain does not revoke current work or its heartbeats.
    db.heartbeat(
        &first.id,
        "failed-worker",
        SignedDuration::from_secs(120),
        now,
    )
    .unwrap();
    let second_task = task();
    db.insert_task(&second_task).unwrap();
    db.insert_attempt(&attempt(&second_task.id, 1)).unwrap();
    assert!(
        db.lease_next_attempt(
            "personal",
            "failed-worker",
            SignedDuration::from_secs(120),
            now
        )
        .unwrap()
        .is_none()
    );
    let expired = now + SignedDuration::from_secs(121);
    assert_eq!(
        db.expire_leases(expired).unwrap(),
        std::slice::from_ref(&first.id)
    );
    drop(db);
    let mut db = Db::open(&path).unwrap();
    assert_eq!(
        db.pending_lost_attempts().unwrap(),
        [db.get_attempt(&first.id).unwrap()]
    );
    let retry = attempt(&t.id, 2);
    assert!(db.recover_lost_attempt(&first.id, Some(&retry), 1).unwrap());
    assert!(!db.recover_lost_attempt(&first.id, Some(&retry), 1).unwrap());
    db.drain_worker("personal", "failed-worker", false, "operator")
        .unwrap();
    db.observe_worker("personal", "failed-worker", Some(false), None, expired)
        .unwrap();
    assert!(
        db.lease_next_attempt(
            "personal",
            "failed-worker",
            SignedDuration::from_secs(120),
            expired
        )
        .unwrap()
        .is_none()
    );
    let other = db
        .lease_next_attempt(
            "personal",
            "healthy-worker",
            SignedDuration::from_secs(120),
            expired,
        )
        .unwrap()
        .unwrap();
    // The healthy worker may finish unrelated queued work before the retry.
    db.cancel_attempt(&other.0.id, "operator").unwrap();
    let leased_retry = if other.0.id == retry.id {
        panic!("older unrelated work should be selected first");
    } else {
        db.lease_next_attempt(
            "personal",
            "healthy-worker",
            SignedDuration::from_secs(120),
            expired,
        )
        .unwrap()
        .unwrap()
    };
    assert_eq!(leased_retry.0.id, retry.id);
    assert!(
        db.lease_next_attempt(
            "personal",
            "healthy-worker",
            SignedDuration::from_secs(120),
            expired
        )
        .unwrap()
        .is_none()
    );
    db.expire_leases(expired + SignedDuration::from_secs(121))
        .unwrap();
    let third = attempt(&t.id, 3);
    assert!(!db.recover_lost_attempt(&retry.id, Some(&third), 1).unwrap());
    assert_eq!(db.get_task(&t.id).unwrap().state, TaskState::NeedsHuman);
    assert_eq!(db.list_attempts(&t.id).unwrap().len(), 2);
    assert!(
        db.heartbeat(
            &first.id,
            "failed-worker",
            SignedDuration::from_secs(120),
            expired
        )
        .is_err()
    );
    let workers = db.list_workers().unwrap();
    assert_eq!(workers.len(), 2);
    assert!(workers.iter().all(|w| w.cooldown_until.is_some()));
}

#[test]
fn forgetting_a_worker_leaves_its_lease_to_expire_and_recover() {
    let mut db = Db::open_in_memory().unwrap();
    let t = task();
    db.insert_task(&t).unwrap();
    let first = attempt(&t.id, 1);
    db.insert_attempt(&first).unwrap();
    let now = Timestamp::now();
    db.observe_worker("personal", "removed", None, None, now)
        .unwrap();
    db.observe_worker("personal", "kept", None, None, now)
        .unwrap();
    db.lease_next_attempt("personal", "removed", SignedDuration::from_secs(120), now)
        .unwrap()
        .unwrap();

    db.forget_unlisted_workers(&[("personal", "kept")]).unwrap();
    let workers = db.list_workers().unwrap();
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0].worker_id, "kept");

    let lost = db
        .expire_leases(now + SignedDuration::from_secs(121))
        .unwrap();
    assert_eq!(lost, vec![first.id.clone()]);
    let retry = attempt(&t.id, 2);
    assert!(db.recover_lost_attempt(&first.id, Some(&retry), 1).unwrap());
    assert_eq!(db.list_workers().unwrap().len(), 1);
}

#[test]
fn recovery_never_reopens_closed_tasks_or_reruns_publication_history() {
    for closed in [false, true] {
        let mut db = Db::open_in_memory().unwrap();
        let t = task();
        db.insert_task(&t).unwrap();
        let a = attempt(&t.id, 1);
        db.insert_attempt(&a).unwrap();
        let now = Timestamp::now();
        db.lease_next_attempt("personal", "worker", SignedDuration::from_secs(120), now)
            .unwrap();
        db.expire_leases(now + SignedDuration::from_secs(121))
            .unwrap();
        if closed {
            db.set_task_state(&t.id, TaskState::Closed, "operator")
                .unwrap();
        } else {
            db.record_event(
                Some(&t.id),
                Some(&a.id),
                "operator",
                "publication.planned",
                serde_json::json!({}),
            )
            .unwrap();
        }
        assert!(
            !db.recover_lost_attempt(&a.id, Some(&attempt(&t.id, 2)), 2)
                .unwrap()
        );
        assert_eq!(db.list_attempts(&t.id).unwrap().len(), 1);
        assert_eq!(
            db.get_task(&t.id).unwrap().state,
            if closed {
                TaskState::Closed
            } else {
                TaskState::NeedsHuman
            }
        );
    }
}

#[test]
fn a_prior_accepted_record_blocks_automatic_reexecution_of_a_lost_revision() {
    let mut db = Db::open_in_memory().unwrap();
    let task = task();
    db.insert_task(&task).unwrap();
    let first = attempt(&task.id, 1);
    db.insert_attempt(&first).unwrap();
    let now = Timestamp::now();
    db.lease_next_attempt("personal", "worker-1", SignedDuration::from_secs(120), now)
        .unwrap();
    db.record_upload(&first.id, "worker-1", &artifact('b'), None, None)
        .unwrap();
    db.judge_attempt(&first.id, vec![], false).unwrap();
    let revision = attempt(&task.id, 2);
    db.insert_attempt(&revision).unwrap();
    db.lease_next_attempt("personal", "worker-2", SignedDuration::from_secs(120), now)
        .unwrap();
    db.expire_leases(now + SignedDuration::from_secs(121))
        .unwrap();
    assert!(
        !db.recover_lost_attempt(&revision.id, Some(&attempt(&task.id, 3)), 2)
            .unwrap()
    );
    assert_eq!(db.get_task(&task.id).unwrap().state, TaskState::NeedsHuman);
    assert_eq!(db.list_attempts(&task.id).unwrap().len(), 2);
}

fn task() -> Task {
    let now = Timestamp::now();
    Task {
        id: new_id("tsk"),
        number: 0,
        project: "acme-roles".into(),
        kind: TaskKind::Manual,
        created_at: now,
        updated_at: now,
        created_by: "slavi".into(),
        instructions: "bump it".into(),
        delivery_mode: DeliveryMode::MergeRequest,
        agent_profile: "codex-personal".into(),
        policy_snapshot: "{}".into(),
        policy_digest: "0".repeat(64),
        state: TaskState::Working,
        repositories: vec![TaskRepository {
            repository_id: "ansible-role-notes".into(),
            branch: "main".into(),
            base_commit: "0".repeat(40),
        }],
    }
}

fn attempt(task_id: &str, number: u32) -> Attempt {
    let now = Timestamp::now();
    Attempt {
        id: new_id("att"),
        task_id: task_id.into(),
        number,
        state: AttemptState::Queued,
        created_at: now,
        updated_at: now,
        worker_pool: "personal".into(),
        job: artifact('a'),
        human_feedback: None,
        not_before: None,
        attempt_record: None,
        result: None,
        outcome: None,
        validation_problems: vec![],
    }
}

#[test]
fn discovery_queue_and_source_claim_are_atomic() {
    let mut db = Db::open_in_memory().unwrap();
    let mut t = task();
    t.kind = TaskKind::PullRequest;
    t.delivery_mode = DeliveryMode::Shadow;
    let source = TrackedPullRequest {
        id: new_id("pr"),
        project: t.project.clone(),
        repository_id: "role".into(),
        forge: "fake".into(),
        remote: "org/role".into(),
        number: 1,
        url: "http://fake.invalid/1".into(),
        title: "Update library".into(),
        closed: false,
        handler_id: "renovate".into(),
        observed_head: "a".repeat(40),
        head_observed_at: Timestamp::now(),
        last_task_id: Some(t.id.clone()),
        runs: 1,
        paused: false,
        hold: None,
        status: "queued".into(),
        follow_up: None,
        target_conflict: None,
        target_conflict_waived_head: None,
        reevaluations: Default::default(),
        queued_run_task_id: None,
    };
    let mut old_record = serde_json::to_value(&source).unwrap();
    old_record.as_object_mut().unwrap().remove("follow_up");
    let restored: TrackedPullRequest = serde_json::from_value(old_record).unwrap();
    assert_eq!(restored, source);
    let invalid = attempt("missing-task", 1);
    assert!(db.insert_discovery_task(&t, &invalid, &source).is_err());
    assert!(db.list_tasks(None).unwrap().is_empty());
    assert!(db.list_pull_request_sources(None).unwrap().is_empty());
    db.insert_discovery_task(&t, &attempt(&t.id, 1), &source)
        .unwrap();
    assert_eq!(db.list_tasks(None).unwrap().len(), 1);
    assert_eq!(db.get_pull_request_source(&source.id).unwrap(), source);
    let mut scheduled = source.clone();
    scheduled.follow_up = Some(PullRequestFollowUp {
        at: Timestamp::now() + SignedDuration::from_mins(2),
        reason: PullRequestFollowUpReason::Checks,
    });
    db.save_pull_request_source(&scheduled).unwrap();
    assert_eq!(db.get_pull_request_source(&source.id).unwrap(), scheduled);
    assert!(
        db.lease_next_attempt(
            "personal",
            "worker",
            SignedDuration::from_mins(1),
            Timestamp::now()
        )
        .unwrap()
        .is_some()
    );
}

#[test]
fn superseding_closes_the_task_and_reschedules_its_source_atomically() {
    let mut db = Db::open_in_memory().unwrap();
    let mut t = task();
    t.kind = TaskKind::PullRequest;
    let source = TrackedPullRequest {
        id: new_id("pr"),
        project: t.project.clone(),
        repository_id: "role".into(),
        forge: "fake".into(),
        remote: "org/role".into(),
        number: 1,
        url: "http://fake.invalid/1".into(),
        title: "Update library".into(),
        closed: false,
        handler_id: "renovate".into(),
        observed_head: "a".repeat(40),
        head_observed_at: Timestamp::now(),
        last_task_id: Some(t.id.clone()),
        runs: 1,
        paused: true,
        hold: None,
        status: "held".into(),
        follow_up: None,
        target_conflict: None,
        target_conflict_waived_head: None,
        reevaluations: Default::default(),
        queued_run_task_id: None,
    };
    let held = attempt(&t.id, 1);
    db.insert_discovery_task(&t, &held, &source).unwrap();
    let mut rescheduled = source.clone();
    rescheduled.paused = false;
    rescheduled.observed_head = "b".repeat(40);
    rescheduled.follow_up = Some(PullRequestFollowUp {
        at: Timestamp::now(),
        reason: PullRequestFollowUpReason::Settling,
    });
    // Another record for the same pull request violates its uniqueness when saved last.
    let mut conflicting = rescheduled.clone();
    conflicting.id = new_id("pr");
    assert!(
        db.supersede_source_task(
            &t.id,
            &held.id,
            "orchestrator",
            serde_json::json!({}),
            &conflicting
        )
        .is_err()
    );
    assert_eq!(db.get_task(&t.id).unwrap().state, TaskState::Working);
    assert_eq!(db.get_pull_request_source(&source.id).unwrap(), source);
    assert!(
        db.list_events(&t.id)
            .unwrap()
            .iter()
            .all(|event| event.kind != "assessment.superseded")
    );

    db.supersede_source_task(
        &t.id,
        &held.id,
        "orchestrator",
        serde_json::json!({}),
        &rescheduled,
    )
    .unwrap();
    assert_eq!(db.get_task(&t.id).unwrap().state, TaskState::Closed);
    assert_eq!(db.get_pull_request_source(&source.id).unwrap(), rescheduled);
    assert!(
        db.list_events(&t.id)
            .unwrap()
            .iter()
            .any(|event| event.kind == "assessment.superseded")
    );
    assert!(
        db.supersede_source_task(
            &t.id,
            &held.id,
            "orchestrator",
            serde_json::json!({}),
            &rescheduled
        )
        .is_err(),
        "a terminal task cannot be superseded again"
    );
}

#[test]
fn ci_wait_and_poll_deadline_survive_restart_and_stop_on_state_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let mut db = Db::open(&path).unwrap();
    let t = task();
    db.insert_task(&t).unwrap();
    let now = Timestamp::now();
    let due = now + SignedDuration::from_mins(10);
    db.wait_for_source_ci(&t.id, due).unwrap();
    drop(db);
    let mut db = Db::open(&path).unwrap();
    assert_eq!(db.get_task(&t.id).unwrap().state, TaskState::WaitingForCi);
    assert!(!db.claim_source_ci_check(&t.id, now, due).unwrap());
    let next = due + SignedDuration::from_mins(10);
    assert!(db.claim_source_ci_check(&t.id, due, next).unwrap());
    assert!(!db.clone().claim_source_ci_check(&t.id, due, next).unwrap());
    drop(db);
    let mut db = Db::open(&path).unwrap();
    assert!(!db.claim_source_ci_check(&t.id, due, next).unwrap());
    db.set_task_state(&t.id, TaskState::Closed, "human")
        .unwrap();
    assert!(
        !db.claim_source_ci_check(&t.id, next, next + SignedDuration::from_mins(10))
            .unwrap()
    );
    assert!(db.wait_for_source_ci(&t.id, next).is_err());
}

#[test]
fn task_round_trip_and_transitions() {
    let mut db = Db::open_in_memory().unwrap();
    let t = task();
    db.insert_task(&t).unwrap();
    let loaded = db.get_task(&t.id).unwrap();
    assert_eq!(loaded.repositories, t.repositories);
    assert_eq!(loaded.state, TaskState::Working);

    db.set_task_state(&t.id, TaskState::AwaitingReview, "orchestrator")
        .unwrap();
    db.set_task_state(&t.id, TaskState::Done, "slavi").unwrap();
    assert!(matches!(
        db.set_task_state(&t.id, TaskState::Working, "slavi"),
        Err(StoreError::InvalidTransition { .. })
    ));
    assert_eq!(db.list_tasks(Some(TaskState::Done)).unwrap().len(), 1);
    assert_eq!(db.list_tasks(Some(TaskState::Working)).unwrap().len(), 0);

    let events = db.list_events(&t.id).unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].kind, "task.created");
    assert_eq!(events[2].payload["to"], "done");
}

#[test]
fn lease_lifecycle() {
    let mut db = Db::open_in_memory().unwrap();
    let t = task();
    db.insert_task(&t).unwrap();
    let a = attempt(&t.id, 1);
    db.insert_attempt(&a).unwrap();

    let now = Timestamp::now();
    assert!(
        db.lease_next_attempt("other-pool", "w1", SignedDuration::from_mins(5), now)
            .unwrap()
            .is_none()
    );
    let (leased, lease) = db
        .lease_next_attempt("personal", "w1", SignedDuration::from_mins(5), now)
        .unwrap()
        .unwrap();
    assert_eq!(leased.id, a.id);
    assert_eq!(lease.worker_id, "w1");
    assert!(
        db.lease_next_attempt("personal", "w2", SignedDuration::from_mins(5), now)
            .unwrap()
            .is_none()
    );

    // Another worker cannot heartbeat or upload.
    assert!(
        db.heartbeat(&a.id, "w2", SignedDuration::from_mins(5), now)
            .is_err()
    );
    assert!(
        db.record_upload(&a.id, "w2", &artifact('b'), None, None)
            .is_err()
    );

    let lease = db
        .heartbeat(&a.id, "w1", SignedDuration::from_mins(10), now)
        .unwrap();
    assert_eq!(lease.expires_at, now + SignedDuration::from_mins(10));

    db.record_upload(
        &a.id,
        "w1",
        &artifact('b'),
        Some(&artifact('c')),
        Some(Outcome::Proposal),
    )
    .unwrap();
    let uploaded = db.get_attempt(&a.id).unwrap();
    assert_eq!(uploaded.state, AttemptState::Uploaded);
    assert_eq!(uploaded.outcome, Some(Outcome::Proposal));
    assert_eq!(uploaded.result, Some(artifact('c')));
    assert!(db.get_lease(&a.id).unwrap().is_none());

    assert_eq!(
        db.judge_attempt(&a.id, vec!["bad".into()], false).unwrap(),
        AttemptState::Invalid
    );
    assert_eq!(
        db.get_attempt(&a.id).unwrap().validation_problems,
        vec!["bad".to_string()]
    );
    assert!(db.judge_attempt(&a.id, vec![], false).is_err());
}

#[test]
fn heartbeats_cannot_revive_expired_leases_or_cross_a_fixed_deadline() {
    let mut db = Db::open_in_memory().unwrap();
    let t = task();
    let a = attempt(&t.id, 1);
    db.insert_task(&t).unwrap();
    db.insert_attempt(&a).unwrap();
    let start = Timestamp::now();
    db.lease_next_attempt("personal", "w1", SignedDuration::from_mins(5), start)
        .unwrap()
        .unwrap();
    let deadline = start + SignedDuration::from_mins(8);
    let lease = db
        .heartbeat_until(
            &a.id,
            "w1",
            SignedDuration::from_mins(10),
            start + SignedDuration::from_mins(4),
            deadline,
        )
        .unwrap();
    assert_eq!(lease.expires_at, deadline);
    assert!(
        db.heartbeat_until(
            &a.id,
            "w1",
            SignedDuration::from_mins(10),
            deadline,
            deadline
        )
        .is_err()
    );
    assert!(
        db.heartbeat(&a.id, "w1", SignedDuration::from_mins(10), deadline)
            .is_err()
    );
    assert_eq!(
        db.expire_leases(deadline + SignedDuration::from_secs(1))
            .unwrap(),
        std::slice::from_ref(&a.id)
    );
    assert_eq!(db.get_attempt(&a.id).unwrap().state, AttemptState::Lost);
}

#[test]
fn overdue_pre_upgrade_lease_is_shortened_only_by_its_owner() {
    let mut db = Db::open_in_memory().unwrap();
    let t = task();
    let a = attempt(&t.id, 1);
    db.insert_task(&t).unwrap();
    db.insert_attempt(&a).unwrap();
    let start = Timestamp::now();
    let original = start + SignedDuration::from_hours(24);
    db.lease_next_attempt("personal", "w1", SignedDuration::from_hours(24), start)
        .unwrap()
        .unwrap();
    let deadline = start + SignedDuration::from_hours(2);
    let now = start + SignedDuration::from_hours(3);
    assert!(
        db.heartbeat_until(&a.id, "w2", SignedDuration::from_mins(15), now, deadline)
            .is_err()
    );
    assert_eq!(
        db.get_lease(&a.id)
            .unwrap()
            .unwrap()
            .expires_at
            .unix_micros(),
        original.unix_micros()
    );
    assert!(
        db.heartbeat_until(&a.id, "w1", SignedDuration::from_mins(15), now, deadline)
            .is_err()
    );
    assert_eq!(db.expire_leases(now).unwrap(), [a.id]);
}

#[test]
fn expired_leases_become_lost() {
    let mut db = Db::open_in_memory().unwrap();
    let t = task();
    db.insert_task(&t).unwrap();
    let a = attempt(&t.id, 1);
    db.insert_attempt(&a).unwrap();
    let now = Timestamp::now();
    db.lease_next_attempt("personal", "w1", SignedDuration::from_mins(5), now)
        .unwrap()
        .unwrap();
    assert!(
        db.expire_leases(now + SignedDuration::from_mins(4))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.expire_leases(now + SignedDuration::from_mins(6))
            .unwrap(),
        vec![a.id.clone()]
    );
    assert_eq!(db.get_attempt(&a.id).unwrap().state, AttemptState::Lost);
    assert_eq!(db.latest_attempt(&t.id).unwrap().unwrap().number, 1);
}

#[test]
fn merge_requests_upsert() {
    let mut db = Db::open_in_memory().unwrap();
    let t = task();
    db.insert_task(&t).unwrap();
    let mut mr = PublishedMergeRequest {
        task_id: t.id.clone(),
        repository_id: "ansible-role-notes".into(),
        forge: "github-acme".into(),
        number: 74,
        url: "https://example.invalid/pr/74".into(),
        source_branch: "artidezi/tsk_x".into(),
        head_commit: "1".repeat(40),
        state: MergeRequestState::Open,
        updated_at: Timestamp::now(),
    };
    db.upsert_merge_request(&mr).unwrap();
    mr.head_commit = "2".repeat(40);
    mr.state = MergeRequestState::Merged;
    db.upsert_merge_request(&mr).unwrap();
    let loaded = db
        .get_merge_request(&t.id, "ansible-role-notes")
        .unwrap()
        .unwrap();
    assert_eq!(loaded.head_commit, "2".repeat(40));
    assert_eq!(loaded.state, MergeRequestState::Merged);
    assert_eq!(db.list_merge_requests(&t.id).unwrap().len(), 1);
}

#[test]
fn database_file_persists() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("artidezi.sqlite");
    let t = task();
    {
        let mut db = Db::open(&path).unwrap();
        db.insert_task(&t).unwrap();
    }
    let db = Db::open(&path).unwrap();
    assert_eq!(db.get_task(&t.id).unwrap().id, t.id);
}

#[test]
fn task_numbers_backfill_and_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.sqlite");
    let legacy = rusqlite::Connection::open(&path).unwrap();
    legacy
        .execute_batch(include_str!("../src/migrations/0001_initial.sql"))
        .unwrap();
    legacy
        .execute_batch(include_str!("../src/migrations/0002_pr_discovery.sql"))
        .unwrap();
    legacy.pragma_update(None, "user_version", 2).unwrap();
    for (id, date) in [("old-b", "2026-01-02"), ("old-a", "2026-01-01")] {
        legacy.execute(
            "INSERT INTO tasks VALUES (?1, 'project', 'manual', ?2, ?2, 'admin', 'Existing task', 'merge_request', 'fake', '{}', '', 'working')",
            rusqlite::params![id, format!("{date}T00:00:00Z")],
        ).unwrap();
    }
    drop(legacy);
    let mut db = Db::open(&path).unwrap();
    assert_eq!(db.get_task_by_number(1).unwrap().id, "old-a");
    assert_eq!(db.get_task("old-b").unwrap().number, 2);
    let new = task();
    db.insert_task(&new).unwrap();
    assert_eq!(db.get_task(&new.id).unwrap().number, 3);
    drop(db);
    let mut db = Db::open(&path).unwrap();
    assert_eq!(db.get_task_by_number(3).unwrap().id, new.id);
    let next = task();
    db.insert_task(&next).unwrap();
    assert_eq!(db.get_task(&next.id).unwrap().number, 4);
    assert!(db.get_task_by_number(999).is_err());
}

#[test]
fn cloned_handles_lease_once_and_share_cancellation() {
    use std::sync::{Arc, Barrier};
    let mut db = Db::open_in_memory().unwrap();
    let t = task();
    let a = attempt(&t.id, 1);
    db.insert_task(&t).unwrap();
    db.insert_attempt(&a).unwrap();
    let barrier = Arc::new(Barrier::new(8));
    let winners = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let mut handle = db.clone();
                let barrier = barrier.clone();
                scope.spawn(move || {
                    barrier.wait();
                    handle
                        .lease_next_attempt(
                            "personal",
                            &format!("worker-{i}"),
                            SignedDuration::from_mins(1),
                            Timestamp::now(),
                        )
                        .unwrap()
                })
            })
            .collect();
        threads
            .into_iter()
            .filter_map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(winners.len(), 1);
    let mut transport = db.clone();
    transport
        .heartbeat(
            &a.id,
            &winners[0].1.worker_id,
            SignedDuration::from_mins(1),
            Timestamp::now(),
        )
        .unwrap();
    assert!(db.get_lease(&a.id).unwrap().is_some());
    db.cancel_attempt(&a.id, "admin").unwrap();
    assert!(
        transport
            .heartbeat(
                &a.id,
                &winners[0].1.worker_id,
                SignedDuration::from_mins(1),
                Timestamp::now()
            )
            .is_err()
    );
    assert!(transport.get_lease(&a.id).unwrap().is_none());
    assert_eq!(
        transport.get_attempt(&a.id).unwrap().state,
        AttemptState::Cancelled
    );
}

#[test]
fn pausing_queued_work_races_safely_with_leasing() {
    use std::sync::{Arc, Barrier};
    for _ in 0..16 {
        let mut db = Db::open_in_memory().unwrap();
        let t = task();
        let a = attempt(&t.id, 1);
        db.insert_task(&t).unwrap();
        db.insert_attempt(&a).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let mut transport = db.clone();
        let mut control = db.clone();
        let gate = barrier.clone();
        let (leased, paused) = std::thread::scope(|scope| {
            let worker = scope.spawn(move || {
                gate.wait();
                transport
                    .lease_next_attempt(
                        "personal",
                        "worker",
                        SignedDuration::from_mins(1),
                        Timestamp::now(),
                    )
                    .unwrap()
            });
            let pause = scope.spawn(|| {
                barrier.wait();
                control.cancel_queued_attempt(&a.id, "admin").unwrap()
            });
            (worker.join().unwrap(), pause.join().unwrap())
        });
        assert_eq!(paused, leased.is_none());
        assert_eq!(
            db.get_attempt(&a.id).unwrap().state,
            if paused {
                AttemptState::Cancelled
            } else {
                AttemptState::Leased
            }
        );
        assert_eq!(db.get_lease(&a.id).unwrap().is_none(), paused);
    }
}

#[test]
fn transient_retry_backoff_budget_and_maintenance_survive_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("state.sqlite");
    let mut db = Db::open(&path).unwrap();
    let t = task();
    db.insert_task(&t).unwrap();
    let now = Timestamp::now();
    db.set_discovery_paused(true, "operator").unwrap();
    for number in 1..=3 {
        let current = if number == 1 {
            let a = attempt(&t.id, 1);
            db.insert_attempt(&a).unwrap();
            a
        } else {
            db.latest_attempt(&t.id).unwrap().unwrap()
        };
        let run_at = current.not_before.unwrap_or(now);
        if number > 1 {
            assert!(
                db.lease_next_attempt(
                    "personal",
                    "worker",
                    SignedDuration::from_secs(120),
                    run_at - SignedDuration::from_millis(1)
                )
                .unwrap()
                .is_none()
            );
        }
        db.lease_next_attempt("personal", "worker", SignedDuration::from_secs(120), run_at)
            .unwrap()
            .unwrap();
        db.record_upload(&current.id, "worker", &artifact('b'), None, None)
            .unwrap();
        db.judge_attempt(&current.id, vec!["no result document".into()], false)
            .unwrap();
        db.record_transient_failure(&current.id, "model_capacity")
            .unwrap();
        let next = attempt(&t.id, number + 1);
        let replaced = db
            .recover_transient_attempt(&current.id, &next, 2, run_at)
            .unwrap();
        assert_eq!(replaced, number <= 2);
        drop(db);
        db = Db::open(&path).unwrap();
        assert!(db.discovery_paused().unwrap());
    }
    assert_eq!(db.get_task(&t.id).unwrap().state, TaskState::NeedsHuman);
    assert_eq!(db.list_attempts(&t.id).unwrap().len(), 3);
    db.set_discovery_paused(false, "operator").unwrap();
    assert!(!db.discovery_paused().unwrap());
}

#[test]
fn a_database_from_a_newer_version_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("newer.sqlite");
    drop(Db::open(&path).unwrap());
    let connection = rusqlite::Connection::open(&path).unwrap();
    let version: i64 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert!(version > 0);
    connection
        .pragma_update(None, "user_version", version + 1)
        .unwrap();
    drop(connection);

    assert!(matches!(
        Db::open(&path),
        Err(artidezi_store::StoreError::SchemaTooNew { .. })
    ));
    let connection = rusqlite::Connection::open(&path).unwrap();
    let after: i64 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(after, version + 1);
}

#[test]
fn holding_a_task_records_its_state_source_and_event_together() {
    let mut db = Db::open_in_memory().unwrap();
    let mut t = task();
    t.kind = TaskKind::PullRequest;
    let mut source = TrackedPullRequest {
        id: new_id("pr"),
        project: t.project.clone(),
        repository_id: "role".into(),
        forge: "fake".into(),
        remote: "org/role".into(),
        number: 1,
        url: "http://fake.invalid/1".into(),
        title: "Update library".into(),
        closed: false,
        handler_id: "renovate".into(),
        observed_head: "a".repeat(40),
        head_observed_at: Timestamp::now(),
        last_task_id: Some(t.id.clone()),
        runs: 1,
        paused: false,
        hold: None,
        status: "queued".into(),
        follow_up: None,
        target_conflict: None,
        target_conflict_waived_head: None,
        reevaluations: Default::default(),
        queued_run_task_id: None,
    };
    let held = attempt(&t.id, 1);
    db.insert_discovery_task(&t, &held, &source).unwrap();
    let place = |db: &mut Db, source: &TrackedPullRequest, state| {
        db.hold_task(
            TaskHold {
                task_id: &t.id,
                attempt_id: &held.id,
                state,
                event: "delivery.retry_scheduled",
                payload: serde_json::json!({}),
                source: Some(source),
                hold: None,
            },
            "orchestrator",
        )
    };
    let mut hold = Hold::new(HoldReason::Delivery, "unavailable");
    hold.next_at = Some(Timestamp::now());
    source.place_hold(hold);
    assert!(!source.paused, "a delivery retry is not a pause");
    // Saving the source last fails: nothing of the hold may remain.
    let mut conflicting = source.clone();
    conflicting.id = new_id("pr");
    assert!(place(&mut db, &conflicting, TaskState::WaitingToRetry).is_err());
    assert_eq!(db.get_task(&t.id).unwrap().state, TaskState::Working);
    assert!(
        db.list_events(&t.id)
            .unwrap()
            .iter()
            .all(|event| event.kind != "delivery.retry_scheduled")
    );
    place(&mut db, &source, TaskState::WaitingToRetry).unwrap();
    assert_eq!(db.get_task(&t.id).unwrap().state, TaskState::WaitingToRetry);
    assert_eq!(db.get_pull_request_source(&source.id).unwrap(), source);

    // Automation neither replaces nor releases an operator's pause.
    source.place_hold(Hold::new(HoldReason::OperatorPause, "paused"));
    let paused = source.clone();
    source.place_hold(Hold::new(HoldReason::Question, "asks"));
    assert_eq!(source, paused);
    assert!(source.paused);

    // A hold kind this controller does not know stays readable and waits for a person.
    let mut newer = serde_json::to_value(&source).unwrap();
    newer["hold"]["reason"] = "from_the_future".into();
    newer["hold"]["releases"] = serde_json::json!(["eclipse"]);
    let read: TrackedPullRequest = serde_json::from_value(newer).unwrap();
    assert_eq!(read.hold.unwrap().reason, HoldReason::Unclassified);
}

#[test]
fn task_summaries_filter_by_state_and_project_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Db::open(&dir.path().join("db.sqlite")).unwrap();
    let mut tasks = vec![];
    for (project, state) in [
        ("roles", TaskState::Working),
        ("roles", TaskState::NeedsHuman),
        ("playbook", TaskState::NeedsHuman),
        ("roles", TaskState::Closed),
    ] {
        let mut t = task();
        t.project = project.into();
        db.insert_task(&t).unwrap();
        if state != TaskState::Working {
            db.set_task_state(&t.id, state, "slavi").unwrap();
        }
        tasks.push(db.get_task(&t.id).unwrap());
    }
    let numbers = |filter: TaskFilter| -> Vec<i64> {
        db.list_task_summaries(&filter)
            .unwrap()
            .iter()
            .map(|t| t.number)
            .collect()
    };
    assert_eq!(numbers(TaskFilter::default()), [4, 3, 2, 1]);
    let held = TaskFilter {
        state: Some(TaskState::NeedsHuman),
        ..Default::default()
    };
    assert_eq!(numbers(held.clone()), [3, 2]);
    assert_eq!(
        numbers(TaskFilter {
            project: Some("roles".into()),
            ..held.clone()
        }),
        [2]
    );
    assert_eq!(
        numbers(TaskFilter {
            limit: Some(1),
            ..held
        }),
        [3]
    );
    assert_eq!(
        numbers(TaskFilter {
            project: Some("absent".into()),
            ..Default::default()
        }),
        Vec::<i64>::new()
    );

    let full = &tasks[1];
    let summary = db
        .list_task_summaries(&TaskFilter::default())
        .unwrap()
        .remove(2);
    let mut expected = serde_json::to_value(full).unwrap();
    let fields = expected.as_object_mut().unwrap();
    fields.remove("instructions").unwrap();
    fields.remove("policy_snapshot").unwrap();
    assert_eq!(serde_json::to_value(&summary).unwrap(), expected);
}

#[test]
fn open_sources_left_to_people_by_a_dry_run_are_listed() {
    let mut db = Db::open_in_memory().unwrap();
    let mut source_of = |number: u64, mode: DeliveryMode, state: TaskState, closed: bool| {
        let mut t = task();
        t.kind = TaskKind::PullRequest;
        t.delivery_mode = mode;
        t.state = state;
        db.insert_task(&t).unwrap();
        let source = TrackedPullRequest {
            id: new_id("pr"),
            project: t.project.clone(),
            repository_id: "role".into(),
            forge: "fake".into(),
            remote: "org/role".into(),
            number,
            url: format!("http://fake.invalid/{number}"),
            title: "Update library".into(),
            closed,
            handler_id: "renovate".into(),
            observed_head: "a".repeat(40),
            head_observed_at: Timestamp::now(),
            last_task_id: Some(t.id.clone()),
            runs: 1,
            paused: false,
            hold: None,
            status: "evaluated".into(),
            follow_up: None,
            target_conflict: None,
            target_conflict_waived_head: None,
            reevaluations: Default::default(),
            queued_run_task_id: None,
        };
        db.save_pull_request_source(&source).unwrap();
        source
    };
    let done = source_of(1, DeliveryMode::Shadow, TaskState::Done, false);
    let review = source_of(2, DeliveryMode::Shadow, TaskState::AwaitingReview, false);
    source_of(3, DeliveryMode::Shadow, TaskState::Done, true);
    source_of(4, DeliveryMode::Shadow, TaskState::NeedsHuman, false);
    source_of(5, DeliveryMode::MergeRequest, TaskState::Done, false);
    let mut listed: Vec<u64> = db
        .open_dry_run_sources()
        .unwrap()
        .iter()
        .map(|source| source.number)
        .collect();
    listed.sort_unstable();
    assert_eq!(listed, [done.number, review.number]);
}

#[test]
fn the_first_findings_document_is_final_and_kept_by_retention() {
    let mut db = Db::open_in_memory().unwrap();
    let task = task();
    db.insert_task(&task).unwrap();
    let a = attempt(&task.id, 1);
    db.insert_attempt(&a).unwrap();
    let now = Timestamp::now();
    assert!(db.improvement_findings(&a.id).unwrap().is_none());
    assert!(
        db.receive_improvement_document(&a.id, &task.id, &artifact('c'), "worker-1", now)
            .unwrap()
    );
    // Repeating the same offer is fine; another document is refused.
    assert!(
        db.receive_improvement_document(&a.id, &task.id, &artifact('c'), "worker-1", now)
            .unwrap()
    );
    assert!(
        !db.receive_improvement_document(&a.id, &task.id, &artifact('d'), "worker-1", now)
            .unwrap()
    );
    let findings = db.improvement_findings(&a.id).unwrap().unwrap();
    assert_eq!(findings.state, FindingsState::Received);
    assert_eq!(findings.document, Some(artifact('c')));
    let metadata = db.retention_metadata().unwrap();
    assert!(
        metadata
            .iter()
            .any(|value| value == &serde_json::json!({"sha256": artifact('c').sha256, "size": 10}))
    );
    assert!(
        !metadata
            .iter()
            .any(|value| value == &serde_json::json!({"sha256": artifact('d').sha256, "size": 10}))
    );
}

#[test]
fn accepted_findings_settle_once_with_each_finding_id_once() {
    let mut db = Db::open_in_memory().unwrap();
    let task = task();
    db.insert_task(&task).unwrap();
    let a = attempt(&task.id, 1);
    db.insert_attempt(&a).unwrap();
    let now = Timestamp::now();
    db.lease_next_attempt("personal", "worker-1", SignedDuration::from_secs(120), now)
        .unwrap();
    db.receive_improvement_document(&a.id, &task.id, &artifact('c'), "worker-1", now)
        .unwrap();
    db.record_upload(&a.id, "worker-1", &artifact('b'), None, None)
        .unwrap();
    db.judge_attempt(&a.id, vec![], true).unwrap();
    assert_eq!(
        db.pending_improvement_findings(10).unwrap()[0].state,
        FindingsState::Pending
    );
    // A late offer cannot replace an accepted document.
    assert!(
        !db.receive_improvement_document(&a.id, &task.id, &artifact('d'), "worker-1", now)
            .unwrap()
    );
    let issue = ImprovementIssue {
        finding_id: ImprovementIssue::finding_id(&a.id, 0),
        task_id: task.id.clone(),
        attempt_id: a.id.clone(),
        entry_index: 0,
        project: task.project.clone(),
        repository_id: "role".into(),
        forge: "local".into(),
        forge_api_base_url: None,
        forge_bot_login: Some("bot".into()),
        remote: "org/role".into(),
        kind: ImprovementIssueKind::Fix,
        entry: ImprovementEntry::New,
        covered_issue: None,
        title: Some("Drop a setting".into()),
        state: ImprovementIssueState::Pending,
        issue_number: None,
        issue_url: None,
        retry_count: 0,
        next_attempt_at: None,
        declined: false,
        fix_task_id: None,
        created_at: now,
        updated_at: now,
        gate: None,
        fix_queued_at: None,
        fixed: false,
        close_comment: None,
        observed_at: None,
        observation: None,
    };
    let settlement = FindingsSettlement::Processed(vec![issue.clone(), issue.clone()]);
    assert!(
        db.settle_improvement_findings(&a.id, &settlement, now)
            .unwrap()
    );
    assert!(
        !db.settle_improvement_findings(&a.id, &settlement, now)
            .unwrap()
    );
    let issues = db.list_improvement_issues(&task.id).unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].finding_id, format!("{}:0", a.id));
    assert_eq!(
        db.improvement_findings(&a.id).unwrap().unwrap().state,
        FindingsState::Processed
    );
    assert!(db.pending_improvement_findings(10).unwrap().is_empty());

    // A temporary failure keeps the row pending until its retry time.
    let finding_id = &issues[0].finding_id;
    let later = now + SignedDuration::from_secs(120);
    let retry = ImprovementIssueChange {
        state: ImprovementIssueState::Pending,
        issue: None,
        retry_count: Some(1),
        next_attempt_at: Some(later),
        event: "improvement.retry_scheduled".into(),
        payload: serde_json::json!({"reason": "outage"}),
    };
    assert!(
        db.change_improvement_issue(finding_id, ImprovementIssueState::Pending, &retry, now)
            .unwrap()
    );
    assert!(db.reportable_improvement_attempts(now).unwrap().is_empty());
    assert_eq!(
        db.reportable_improvement_attempts(later).unwrap(),
        vec![a.id.clone()]
    );
    let due = db
        .reportable_improvement_issues_of(&a.id, later, 10)
        .unwrap();
    assert_eq!(due[0].retry_count, 1);
    assert!(due[0].next_attempt_at.is_some());
    let opened = ImprovementIssueChange {
        state: ImprovementIssueState::Open,
        issue: Some((7, "https://forge.example.org/org/role/issues/7".into())),
        retry_count: None,
        next_attempt_at: None,
        event: "improvement.issue_opened".into(),
        payload: serde_json::json!({"number": 7}),
    };
    assert!(
        db.change_improvement_issue(finding_id, ImprovementIssueState::Pending, &opened, later)
            .unwrap()
    );
    // The change and its event happen once.
    assert!(
        !db.change_improvement_issue(finding_id, ImprovementIssueState::Pending, &opened, later)
            .unwrap()
    );
    let issue = &db.list_improvement_issues(&task.id).unwrap()[0];
    assert_eq!(issue.state, ImprovementIssueState::Open);
    assert_eq!(issue.issue_number, Some(7));
    assert_eq!(issue.retry_count, 1);
    assert_eq!(issue.next_attempt_at, None);
    assert!(
        db.reportable_improvement_attempts(later)
            .unwrap()
            .is_empty()
    );
    let events = db.list_events(&task.id).unwrap();
    let opened = events
        .iter()
        .filter(|e| e.kind == "improvement.issue_opened")
        .collect::<Vec<_>>();
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0].payload["finding_id"], finding_id.as_str());
    assert_eq!(opened[0].attempt_id.as_deref(), Some(a.id.as_str()));
}

/// An assessment with one open fix row whose fix task, admitted, awaits review with an open PR.
fn fix_awaiting_review(db: &mut Db) -> (String, Task, PublishedMergeRequest) {
    let assessment = task();
    db.insert_task(&assessment).unwrap();
    let a = attempt(&assessment.id, 1);
    db.insert_attempt(&a).unwrap();
    let now = Timestamp::now();
    let finding_id = ImprovementIssue::finding_id(&a.id, 0);
    let row = ImprovementIssue {
        finding_id: finding_id.clone(),
        task_id: assessment.id.clone(),
        attempt_id: a.id.clone(),
        entry_index: 0,
        project: assessment.project.clone(),
        repository_id: "role".into(),
        forge: "local".into(),
        forge_api_base_url: None,
        forge_bot_login: Some("bot".into()),
        remote: "org/role".into(),
        kind: ImprovementIssueKind::Fix,
        entry: ImprovementEntry::New,
        covered_issue: None,
        title: Some("Drop a setting".into()),
        state: ImprovementIssueState::Open,
        issue_number: None,
        issue_url: None,
        retry_count: 0,
        next_attempt_at: None,
        declined: false,
        fix_task_id: None,
        created_at: now,
        updated_at: now,
        gate: None,
        fix_queued_at: None,
        fixed: false,
        close_comment: None,
        observed_at: None,
        observation: None,
    };
    db.lease_next_attempt("personal", "worker-1", SignedDuration::from_secs(120), now)
        .unwrap();
    db.receive_improvement_document(&a.id, &assessment.id, &artifact('c'), "worker-1", now)
        .unwrap();
    db.record_upload(&a.id, "worker-1", &artifact('b'), None, None)
        .unwrap();
    db.judge_attempt(&a.id, vec![], true).unwrap();
    assert!(
        db.settle_improvement_findings(&a.id, &FindingsSettlement::Processed(vec![row]), now)
            .unwrap()
    );
    db.settle_fix_gate(&assessment.id, FixGate::Landed, serde_json::json!({}), now)
        .unwrap();
    let mut fix = task();
    fix.kind = TaskKind::Improvement;
    let fix_attempt = attempt(&fix.id, 1);
    let context = FixContext {
        url: "https://forge.example.org/org/role/issues/7".into(),
        title: "Drop a setting".into(),
        body: "Details".into(),
        comments: vec![],
        total_comments: 0,
        foreign: None,
    };
    assert!(db.store_fix_context(&finding_id, &context, now).unwrap());
    // Built from an older read: the issue was read again since, so nothing is admitted.
    let earlier = now - SignedDuration::from_secs(60);
    assert!(
        !db.admit_fix_batch(&[(
            finding_id.clone(),
            fix.clone(),
            fix_attempt.clone(),
            earlier
        )])
        .unwrap()
    );
    assert!(
        db.admit_fix_batch(&[(finding_id.clone(), fix.clone(), fix_attempt, now)])
            .unwrap()
    );
    let (stored, read_at) = db.fix_context(&finding_id).unwrap().unwrap();
    assert_eq!(stored, context);
    assert!(read_at <= now && now.duration_since(read_at) < SignedDuration::from_millis(1));
    db.set_task_state(&fix.id, TaskState::AwaitingReview, "orchestrator")
        .unwrap();
    let mr = PublishedMergeRequest {
        task_id: fix.id.clone(),
        repository_id: "role".into(),
        forge: "local".into(),
        number: 9,
        url: "https://forge.example.org/org/role/pulls/9".into(),
        source_branch: format!("artidezi/{}", fix.id),
        head_commit: "a".repeat(40),
        state: MergeRequestState::Open,
        updated_at: now,
    };
    db.upsert_merge_request(&mr).unwrap();
    (finding_id, fix, mr)
}

#[test]
fn a_fix_pr_outcome_is_stored_whole_or_not_at_all() {
    let mut db = Db::open_in_memory().unwrap();
    let (finding_id, fix, mr) = fix_awaiting_review(&mut db);
    let mut merged = mr.clone();
    merged.state = MergeRequestState::Merged;
    let outcome = |state| FixPrOutcome {
        merge_request: merged.clone(),
        attempt_id: None,
        event: "merge_request.merged".into(),
        payload: serde_json::json!({"number": 9}),
        row: Some((
            finding_id.clone(),
            FixRowChange {
                fixed: true,
                close_comment: Some(Some("Fixed by #9.".into())),
                ..FixRowChange::event("fix.merged", serde_json::json!({"fix_task": fix.id}))
            },
        )),
        task_state: Some((state, "orchestrator".to_owned())),
    };
    let events = |db: &Db, kind: &str| {
        db.list_events(&fix.id)
            .unwrap()
            .into_iter()
            .chain(
                db.list_events(&db.fix_row_of(&fix.id).unwrap().unwrap().task_id)
                    .unwrap(),
            )
            .filter(|event| event.kind == kind)
            .count()
    };
    // A step that fails, here the task's transition, leaves the receipt open and the row as it
    // was: the next reconciliation observes the merge again.
    assert!(matches!(
        db.record_fix_pr_outcome(&outcome(TaskState::WaitingToRetry)),
        Err(StoreError::InvalidTransition { .. })
    ));
    assert_eq!(
        db.get_merge_request(&fix.id, "role")
            .unwrap()
            .unwrap()
            .state,
        MergeRequestState::Open
    );
    let row = db.fix_row_of(&fix.id).unwrap().unwrap();
    assert!(!row.fixed && row.close_comment.is_none());
    db.change_improvement_issue(
        &finding_id,
        ImprovementIssueState::Open,
        &ImprovementIssueChange {
            state: ImprovementIssueState::Open,
            issue: Some((12, "https://forge.example.org/org/role/issues/12".into())),
            retry_count: None,
            next_attempt_at: None,
            event: "improvement.issue_opened".into(),
            payload: serde_json::json!({"number": 12}),
        },
        Timestamp::now(),
    )
    .unwrap();
    assert!(
        db.fixed_improvement_issues("local", "Org/Role")
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.get_task(&fix.id).unwrap().state,
        TaskState::AwaitingReview
    );
    assert_eq!(events(&db, "merge_request.merged"), 0);
    assert_eq!(events(&db, "fix.merged"), 0);
    let later = Timestamp::now() + SignedDuration::from_secs(3600);
    assert!(db.due_branch_cleanups(later, 10).unwrap().is_empty());

    db.record_fix_pr_outcome(&outcome(TaskState::Done)).unwrap();
    assert_eq!(
        db.get_merge_request(&fix.id, "role")
            .unwrap()
            .unwrap()
            .state,
        MergeRequestState::Merged
    );
    let row = db.fix_row_of(&fix.id).unwrap().unwrap();
    assert!(row.fixed);
    // Snapshots leave the fixed issue out of the closed ones.
    let fixed = db.fixed_improvement_issues("local", "Org/Role").unwrap();
    assert_eq!(fixed.len(), 1);
    assert_eq!(fixed[0].issue_number, Some(12));
    assert!(
        db.fixed_improvement_issues("other", "org/role")
            .unwrap()
            .is_empty()
    );
    assert_eq!(row.close_comment.as_deref(), Some("Fixed by #9."));
    assert_eq!(db.get_task(&fix.id).unwrap().state, TaskState::Done);
    assert_eq!(events(&db, "merge_request.merged"), 1);
    assert_eq!(events(&db, "fix.merged"), 1);
    assert_eq!(db.due_branch_cleanups(later, 10).unwrap().len(), 1);
}

#[test]
fn issue_snapshots_keep_their_closed_issues_until_a_complete_listing() {
    use artidezi_contract::improvements::SnapshotIssue;
    let db = Db::open_in_memory().unwrap();
    let now = Timestamp::now();
    let issue = |number: u64, closed: bool| SnapshotIssue {
        number,
        title: format!("Issue {number}"),
        author: "ann".into(),
        opened_by_artidezi: false,
        body: String::new(),
        body_truncated: false,
        closed_at: closed.then_some(now),
    };
    let listed = ImprovementIssueSnapshot {
        forge: "local".into(),
        remote: "Org/Role".into(),
        label: "artidezi-improvement".into(),
        bot_login: "bot".into(),
        provider: "forgejo".into(),
        api_base_url: "https://forge.example.org/api/v1/".into(),
        issues: Some(vec![issue(1, false)]),
        omitted: 0,
        closed_issues: Some(vec![issue(2, true)]),
        closed_omitted: 3,
        listed_at: Some(now),
        attempted_at: now,
        failure: None,
        refresh_due: false,
    };
    db.store_improvement_issue_snapshot(&listed).unwrap();
    let read = || {
        db.improvement_issue_snapshot("local", "org/role", "artidezi-improvement")
            .unwrap()
            .unwrap()
    };
    let stored = read();
    assert_eq!(stored.closed_issues, listed.closed_issues);
    assert_eq!(stored.closed_omitted, 3);
    // A failed listing keeps the last complete one, closed issues included.
    let later = now + SignedDuration::from_secs(60);
    db.store_improvement_issue_snapshot(&ImprovementIssueSnapshot {
        issues: None,
        omitted: 0,
        closed_issues: None,
        closed_omitted: 0,
        listed_at: None,
        attempted_at: later,
        failure: Some("timed out".into()),
        ..listed.clone()
    })
    .unwrap();
    let failed = read();
    assert_eq!(failed.closed_issues, listed.closed_issues);
    assert_eq!(failed.closed_omitted, 3);
    assert_eq!(failed.failure.as_deref(), Some("timed out"));
}
