// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::CiLogOutcome;
use crate::github::fixture::{Fixture, Reply, permissions};
use artidezi_contract::time::{SignedDuration, Timestamp};

fn fixture() -> Fixture {
    Fixture::new(&"b".repeat(40), &"a".repeat(40))
}

#[test]
fn discovery_listing_uses_complete_open_pages_without_pr_details() {
    let fixture = fixture();
    let make_pull = |number| {
        json!({
            "number": number,
            "title": "Update library",
            "user": {"login": "renovate[bot]", "type": "Bot"},
            "state": "open",
            "draft": false,
            "head": {"ref": "renovate/library", "sha": "a".repeat(40), "repo": {"full_name": "a-fork/app"}},
            "base": {"ref": "main", "sha": "b".repeat(40), "repo": {"full_name": "org/app"}}
        })
    };
    {
        let mut state = fixture.state.lock().unwrap();
        for (page, pulls) in [
            (1, (1..=100).map(make_pull).collect::<Vec<_>>()),
            (2, vec![make_pull(101)]),
        ] {
            state.overrides.insert(
                format!(
                    "/repos/org/app/pulls?state=open&sort=created&direction=asc&per_page=100&page={page}"
                ),
                Reply::new(200, json!(pulls)),
            );
        }
    }
    let forge = fixture.forge();
    let listed = forge
        .list_open_merge_request_summaries("org/app", None)
        .unwrap();
    assert_eq!(listed.len(), 101);
    assert!(listed.iter().all(|entry| entry.details.is_none()));
    assert_eq!(listed[0].summary.head_commit.as_str(), "a".repeat(40));
    assert_eq!(listed[100].summary.number, 101);
    let state = fixture.state.lock().unwrap();
    let reads = state
        .requests
        .iter()
        .filter(|request| request.method == "GET" && request.path.starts_with("/repos/org/app"))
        .collect::<Vec<_>>();
    assert_eq!(reads.len(), 2);
    assert!(reads.iter().all(|request| request.path.contains("/pulls?")));
}

#[test]
fn selected_failed_job_log_uses_actions_only_token_and_never_forwards_it() {
    let fixture = fixture();
    {
        let mut state = fixture.state.lock().unwrap();
        state.actions_permission = true;
        state.conclusion = "failure".into();
    }
    let forge = fixture.forge();
    let logs = forge.ci_job_logs("org/app", &CommitSha("a".repeat(40)), &["tests".into()]);
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].outcome, CiLogOutcome::Available);
    assert_eq!(logs[0].excerpt.as_deref(), Some("setup\nfailed\n"));
    assert_eq!(logs[0].job_id, Some(27));
    assert!(!logs[0].truncated);
    let state = fixture.state.lock().unwrap();
    assert!(
        state
            .requests
            .iter()
            .any(|r| r.body["permissions"] == crate::github::fixture::actions_read_permissions())
    );
    assert!(
        state
            .requests
            .iter()
            .any(|r| r.path == "/signed-job-log" && !r.headers.contains_key("authorization"))
    );
    assert!(
        !state
            .requests
            .iter()
            .any(|r| r.path == "/repos/org/app/actions/jobs/27/logs"
                && !r.headers.contains_key("authorization"))
    );
}

#[test]
fn selected_logs_fail_closed_on_permission_size_and_source_mismatch() {
    let fixture = fixture();
    let forge = fixture.forge();
    let head = CommitSha("a".repeat(40));
    let names = ["tests".into()];
    assert_eq!(
        forge.ci_job_logs("org/app", &head, &names)[0].outcome,
        CiLogOutcome::PermissionDenied
    );
    {
        let mut state = fixture.state.lock().unwrap();
        state.actions_permission = true;
        state.conclusion = "failure".into();
        let mut oversized = Reply::new(200, serde_json::Value::Null);
        oversized.raw = Some(vec![b'x'; 8 * 1024 * 1024 + 1]);
        state.overrides.insert("/signed-job-log".into(), oversized);
    }
    assert_eq!(
        forge.ci_job_logs("org/app", &head, &names)[0].outcome,
        CiLogOutcome::TooLarge
    );
    {
        let mut state = fixture.state.lock().unwrap();
        state.overrides.remove("/signed-job-log");
        state.overrides.insert("/repos/org/app/actions/runs/9".into(), Reply::new(200, serde_json::json!({"id":9,"head_sha":head.as_str(),"run_attempt":2,"repository":{"full_name":"org/app"}})));
    }
    assert_eq!(
        forge.ci_job_logs("org/app", &head, &names)[0].outcome,
        CiLogOutcome::FetchFailed
    );
}

#[test]
fn selected_logs_report_pending_missing_and_refuse_untrusted_redirects() {
    let fixture = fixture();
    fixture.state.lock().unwrap().actions_permission = true;
    let forge = fixture.forge();
    let head = CommitSha("a".repeat(40));
    assert!(
        forge
            .ci_job_logs("org/app", &head, &["other".into()])
            .is_empty()
    );
    fixture.state.lock().unwrap().conclusion = "running".into();
    assert_eq!(
        forge.ci_job_logs("org/app", &head, &["tests".into()])[0].outcome,
        CiLogOutcome::Pending
    );
    {
        let mut state = fixture.state.lock().unwrap();
        state.conclusion = "failure".into();
        state.overrides.insert(
            "/repos/org/app/actions/jobs/27/logs".into(),
            Reply::new(404, serde_json::Value::Null),
        );
    }
    assert_eq!(
        forge.ci_job_logs("org/app", &head, &["tests".into()])[0].outcome,
        CiLogOutcome::MissingOrInaccessible
    );
    {
        let mut state = fixture.state.lock().unwrap();
        let mut redirect = Reply::new(302, serde_json::Value::Null);
        redirect
            .headers
            .insert("location".into(), "https://example.com/log".into());
        state
            .overrides
            .insert("/repos/org/app/actions/jobs/27/logs".into(), redirect);
    }
    assert_eq!(
        forge.ci_job_logs("org/app", &head, &["tests".into()])[0].outcome,
        CiLogOutcome::FetchFailed
    );
    assert!(
        !fixture
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|r| r.path == "/log")
    );
}

#[test]
fn automatically_selected_jobs_are_capped_and_deterministic() {
    let fixture = fixture();
    {
        let mut state = fixture.state.lock().unwrap();
        state.actions_permission = true;
        state.conclusion = "failure".into();
        let head = state.head.clone();
        let jobs: Vec<_> = [(29, "zeta"), (27, "tests"), (28, "alpha")]
            .into_iter()
            .map(|(id, name)| {
                serde_json::json!({
                    "id": id, "run_id": 9, "head_sha": head, "name": name,
                    "status": if name == "tests" { "completed" } else { "in_progress" },
                    "conclusion": if name == "tests" { Some("failure") } else { None }
                })
            })
            .collect();
        state.overrides.insert(
            "/repos/org/app/actions/runs/9/attempts/1/jobs?per_page=100&page=1".into(),
            Reply::new(200, serde_json::json!({"total_count": 3, "jobs": jobs})),
        );
    }
    let logs = fixture.forge().ci_job_logs(
        "org/app",
        &CommitSha("a".repeat(40)),
        &["zeta".into(), "alpha".into(), "tests".into()],
    );
    assert_eq!(
        logs.iter().map(|log| log.name.as_str()).collect::<Vec<_>>(),
        vec!["tests", "alpha"]
    );
    assert_eq!(logs[0].outcome, CiLogOutcome::Available);
    assert_eq!(logs[1].outcome, CiLogOutcome::Pending);
}

#[test]
fn signed_auth_scoped_tokens_reads_and_conditional_cache() {
    let fixture = fixture();
    let forge = fixture.forge();
    assert_eq!(forge.verify_installation().unwrap(), vec!["org/app"]);
    let first = forge
        .list_open_merge_requests("org/app", Some("renovate[bot]"))
        .unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].head_commit.as_str(), "a".repeat(40));
    assert_eq!(first[0].checks, ChecksState::Success);
    assert_eq!(
        first[0].check_results,
        Some(vec![CheckResult {
            kind: CheckResultKind::CheckRun,
            name: "tests".into(),
            status: "completed".into(),
            conclusion: Some("success".into()),
        }])
    );
    assert_eq!(
        forge.branch_head("org/app", "main").unwrap().as_str(),
        "b".repeat(40)
    );
    assert_eq!(
        forge.merge_request_ref("org/app", 33).unwrap(),
        "refs/pull/33/head"
    );
    assert_eq!(forge.get_merge_request("org/app", 33).unwrap(), first[0]);
    assert_eq!(fixture.state.lock().unwrap().issued, 1);
    assert!(fixture.state.lock().unwrap().not_modified > 0);
    assert!(!forge.writes_allowed());
    let count = fixture.state.lock().unwrap().requests.len();
    let sha = CommitSha("a".repeat(40));
    assert!(
        forge
            .create_merge_request(
                "org/app",
                &NewMergeRequest {
                    title: "x".into(),
                    body: "x".into(),
                    source_branch: "x".into(),
                    target_branch: "main".into(),
                    draft: true
                }
            )
            .is_err()
    );
    assert!(forge.update_merge_request("org/app", 33, "x", "x").is_err());
    assert!(
        forge
            .merge("org/app", 33, &sha, MergeMethod::Merge)
            .is_err()
    );
    assert!(forge.create_tag("org/app", "v1", &sha).is_err());
    assert_eq!(
        fixture.state.lock().unwrap().requests.len(),
        count,
        "write methods must not reach HTTP"
    );
    assert!(
        fixture
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .all(|r| r.method == "GET"
                || (r.method == "POST" && r.path == "/app/installations/42/access_tokens"))
    );
    let credentials = forge.git_credentials("org/app").unwrap().unwrap();
    assert!(!format!("{credentials:?}").contains("fixture-installation-token"));
}

#[test]
fn expires_tokens_before_the_deadline_and_recovers_from_revocation_without_ambient_credentials() {
    let fixture = fixture();
    let forge = fixture.forge();
    forge.verify_installation().unwrap();
    forge
        .tokens
        .lock()
        .unwrap()
        .get_mut("org/app")
        .unwrap()
        .expires_at = Timestamp::now() + SignedDuration::from_secs(60);
    forge.verify_installation().unwrap();
    assert_eq!(fixture.state.lock().unwrap().issued, 2);
    fixture.state.lock().unwrap().overrides.insert(
        "/repos/org/app".into(),
        Reply::new(
            401,
            json!({"message":"fixture-installation-token-private-body"}),
        ),
    );
    let error = forge.verify_installation().unwrap_err().to_string();
    assert!(!error.contains("private-body"));
    assert!(forge.tokens.lock().unwrap().is_empty());
    fixture.state.lock().unwrap().overrides.clear();
    forge.verify_installation().unwrap();
    assert_eq!(fixture.state.lock().unwrap().issued, 3);
}

#[test]
fn wrong_app_installation_permissions_and_token_scope_are_rejected() {
    let good_installation = json!({"id":42,"app_id":17,"account":{"login":"org"},"repository_selection":"selected","permissions":permissions(),"suspended_at":null});
    let good_token = json!({"token":"fixture-installation-token-bad","expires_at":(Timestamp::now()+SignedDuration::from_hours(1)).to_rfc3339(),"permissions":permissions(),"repositories":[{"full_name":"org/app"}]});
    let mut cases = vec![];
    for (field, value) in [
        ("app_id", json!(99)),
        ("account", json!({"login":"other"})),
        ("repository_selection", json!("unknown")),
        ("suspended_at", json!("today")),
    ] {
        let mut v = good_installation.clone();
        v[field] = value;
        cases.push(("/app/installations/42", 200, v));
    }
    let mut missing = good_installation.clone();
    missing["permissions"]
        .as_object_mut()
        .unwrap()
        .remove("checks");
    cases.push(("/app/installations/42", 200, missing));
    for (field, value) in [
        ("repositories", json!([{"full_name":"org/other"}])),
        ("expires_at", json!(Timestamp::now().to_rfc3339())),
    ] {
        let mut v = good_token.clone();
        v[field] = value;
        cases.push(("/app/installations/42/access_tokens", 201, v));
    }
    cases.push((
        "/app",
        200,
        json!({"id":17,"client_id":"another-client","slug":"artidezi-fixture"}),
    ));
    for (path, status, body) in cases {
        let fixture = fixture();
        let forge = fixture.forge();
        fixture
            .state
            .lock()
            .unwrap()
            .overrides
            .insert(path.into(), Reply::new(status, body));
        assert!(forge.verify_installation().is_err(), "{path}");
        assert!(forge.tokens.lock().unwrap().is_empty());
    }
}

#[test]
fn all_repository_installations_still_require_single_repository_tokens() {
    for token_repositories in [vec!["org/app"], vec!["org/app", "org/other"]] {
        let fixture = fixture();
        let forge = fixture.forge();
        {
            let mut state = fixture.state.lock().unwrap();
            state.overrides.insert(
                "/app/installations/42".into(),
                Reply::new(200, json!({
                    "id":42, "app_id":17, "account":{"login":"org"},
                    "repository_selection":"all", "permissions":permissions(), "suspended_at":null
                })),
            );
            state.overrides.insert(
                "/app/installations/42/access_tokens".into(),
                Reply::new(201, json!({
                    "token":"fixture-installation-token-scoped",
                    "expires_at":(Timestamp::now()+SignedDuration::from_hours(1)).to_rfc3339(),
                    "permissions":permissions(),
                    "repositories":token_repositories.iter().map(|name|json!({"full_name":name})).collect::<Vec<_>>()
                })),
            );
        }
        let result = forge.verify_installation();
        if token_repositories.len() == 1 {
            assert_eq!(result.unwrap(), vec!["org/app"]);
        } else {
            assert!(result.is_err(), "overbroad token scope must be rejected");
            assert!(forge.tokens.lock().unwrap().is_empty());
        }
        let before = {
            let state = fixture.state.lock().unwrap();
            let issuance = state.requests.iter().find(|r| r.method == "POST").unwrap();
            assert_eq!(issuance.path, "/app/installations/42/access_tokens");
            assert_eq!(issuance.body["repositories"], json!(["app"]));
            assert_eq!(issuance.body["permissions"], permissions());
            state.requests.len()
        };
        assert!(forge.git_credentials("org/other").is_err());
        assert!(forge.get_merge_request("org/other", 33).is_err());
        assert!(!forge.writes_allowed());
        assert_eq!(fixture.state.lock().unwrap().requests.len(), before);
    }
}

#[test]
fn backoff_stops_requests_and_redirects_never_receive_credentials() {
    for status in [429, 403, 302] {
        let fixture = fixture();
        let forge = fixture.forge();
        let retry = (Timestamp::now() + SignedDuration::from_mins(10)).unix_seconds();
        let mut reply = Reply::new(status, json!({"message":"sensitive-server-body"}));
        reply
            .headers
            .insert("location".into(), "http://127.0.0.1:1/leak".into());
        reply.headers.insert("retry-after".into(), "60".into());
        reply
            .headers
            .insert("x-ratelimit-remaining".into(), "0".into());
        reply
            .headers
            .insert("x-ratelimit-reset".into(), retry.to_string());
        fixture
            .state
            .lock()
            .unwrap()
            .overrides
            .insert("/repos/org/app".into(), reply);
        let error = forge.verify_installation().unwrap_err().to_string();
        assert!(!error.contains("sensitive-server-body"));
        if status != 302 {
            assert!(forge.retry_after().unwrap().unix_seconds() >= retry);
            let count = fixture.state.lock().unwrap().requests.len();
            assert!(forge.verify_installation().is_err());
            assert_eq!(fixture.state.lock().unwrap().requests.len(), count);
        }
        assert_eq!(
            fixture
                .state
                .lock()
                .unwrap()
                .requests
                .iter()
                .filter(|r| r.path == "/repos/org/app")
                .count(),
            1
        );
    }
}

#[test]
fn configured_scope_branch_identity_and_pending_checks_are_enforced() {
    let fixture = fixture();
    let forge = fixture.forge();
    for remote in ["org/other", "other/app", "org/app?x=1", "../app"] {
        assert!(forge.get_merge_request(remote, 33).is_err());
        assert!(forge.git_credentials(remote).is_err());
    }
    assert!(fixture.state.lock().unwrap().requests.is_empty());
    fixture.state.lock().unwrap().overrides.insert(
        "/repos/org/app/branches/release%2Fv1".into(),
        Reply::new(
            200,
            json!({"name":"release/v1","commit":{"sha":"b".repeat(40)}}),
        ),
    );
    forge.branch_head("org/app", "release/v1").unwrap();
    for (conclusion, expected) in [
        ("none", ChecksState::Absent),
        ("running", ChecksState::Pending),
        ("failure", ChecksState::Failure),
        ("skipped", ChecksState::Inconclusive),
        ("success", ChecksState::Success),
    ] {
        fixture.state.lock().unwrap().conclusion = conclusion.into();
        assert_eq!(
            forge.get_merge_request("org/app", 33).unwrap().checks,
            expected
        );
    }
    fixture.state.lock().unwrap().open = false;
    assert_eq!(
        forge.get_merge_request("org/app", 33).unwrap().state,
        MergeRequestState::Closed
    );
    assert!(
        forge
            .list_open_merge_requests("org/app", None)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn source_repositories_get_tokens_that_only_read_code() {
    let fixture = fixture();
    {
        let mut state = fixture.state.lock().unwrap();
        state.actions_permission = true;
        state.source_permissions_only = true;
    }
    // Such an installation does not suffice for a repository whose PRs ArtiDezi handles.
    assert!(fixture.forge().verify_installation().is_err());
    let forge = fixture
        .forge()
        .with_source_repositories(["Org/App".into()].into())
        .unwrap();
    forge.verify_installation().unwrap();
    forge.git_credentials("org/app").unwrap().unwrap();
    assert!(forge.actions_token("org/app").is_err());
    assert!(forge.git_push_credentials("org/app").is_err());
    let state = fixture.state.lock().unwrap();
    assert!(
        state
            .token_permissions
            .values()
            .all(|p| *p == serde_json::json!({"metadata": "read", "contents": "read"}))
    );
    drop(state);
    assert!(
        fixture
            .forge()
            .with_source_repositories(["org/elsewhere".into()].into())
            .is_err()
    );
}

#[test]
fn publication_is_explicit_and_read_tokens_stay_narrow() {
    let fixture = fixture();
    fixture.state.lock().unwrap().publication = true;
    let read_only = fixture.forge();
    read_only.verify_installation().unwrap();
    assert!(!read_only.writes_allowed());
    assert!(read_only.git_push_credentials("org/app").is_err());
    let forge = fixture
        .forge()
        .with_publication_repositories(["org/app".into()].into())
        .unwrap();
    forge.verify_installation().unwrap();
    assert!(forge.writes_allowed_for("org/app"));
    assert!(!forge.writes_allowed_for("org/other"));
    assert!(forge.git_push_credentials("org/other").is_err());
    let fetch = forge.git_credentials("org/app").unwrap().unwrap();
    let push = forge.git_push_credentials("org/app").unwrap().unwrap();
    assert_ne!(fetch.token, push.token);
    let head = CommitSha("a".repeat(40));
    let review = forge
        .create_comment_review("org/app", 33, &head, "No adaptation needed.")
        .unwrap();
    assert_eq!(forge.list_reviews("org/app", 33).unwrap(), vec![review]);
    assert!(
        forge
            .merge("org/app", 33, &head, MergeMethod::Merge)
            .is_err()
    );
    assert!(
        forge
            .create_approval_review("org/app", 33, &head, "Approve")
            .is_err()
    );
    assert!(forge.create_tag("org/app", "v1", &head).is_err());
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.reviews.len(), 1);
    assert!(
        state
            .requests
            .iter()
            .filter(|r| r.path.ends_with("/reviews") && r.method == "POST")
            .all(|r| r.body["event"] == "COMMENT")
    );
}

#[test]
fn closing_comments_on_and_closes_only_an_open_owned_proposal() {
    let fixture = fixture();
    fixture.state.lock().unwrap().publication = true;
    let read_only = fixture.forge();
    let forge = fixture
        .forge()
        .with_publication_repositories(["org/app".into()].into())
        .unwrap();
    fixture
        .state
        .lock()
        .unwrap()
        .branches
        .insert("artidezi/task".into(), "c".repeat(40));
    let proposal = forge
        .create_merge_request(
            "org/app",
            &NewMergeRequest {
                title: "Adapt".into(),
                body: "Adaptation".into(),
                source_branch: "artidezi/task".into(),
                target_branch: "main".into(),
                draft: false,
            },
        )
        .unwrap();
    let head = CommitSha("c".repeat(40));
    let moved = CommitSha("d".repeat(40));
    let expected = crate::ExpectedProposal {
        number: proposal.number,
        source_branch: "artidezi/task",
        target_branch: "main",
        head: &head,
    };
    assert!(
        read_only
            .close_merge_request("org/app", &expected, "Superseded.")
            .is_err()
    );
    let source_head = CommitSha("a".repeat(40));
    let source = crate::ExpectedProposal {
        number: 33,
        source_branch: "renovate/library",
        target_branch: "main",
        head: &source_head,
    };
    assert!(
        forge
            .close_merge_request("org/app", &source, "Superseded.")
            .is_err(),
        "never closes a foreign source"
    );
    for (case, wrong) in [
        (
            "moved head",
            crate::ExpectedProposal {
                head: &moved,
                ..expected
            },
        ),
        (
            "other branch",
            crate::ExpectedProposal {
                source_branch: "artidezi/other",
                ..expected
            },
        ),
        (
            "other target",
            crate::ExpectedProposal {
                target_branch: "develop",
                ..expected
            },
        ),
    ] {
        assert!(
            forge
                .close_merge_request("org/app", &wrong, "Superseded.")
                .is_err(),
            "{case}"
        );
    }
    // A push after the caller's check is refused before any write.
    fixture
        .state
        .lock()
        .unwrap()
        .branches
        .insert("artidezi/task".into(), moved.0.clone());
    assert!(
        forge
            .close_merge_request("org/app", &expected, "Superseded.")
            .is_err()
    );
    assert!(fixture.state.lock().unwrap().comments.is_empty());
    assert_eq!(
        forge
            .get_merge_request("org/app", proposal.number)
            .unwrap()
            .state,
        MergeRequestState::Open
    );
    fixture
        .state
        .lock()
        .unwrap()
        .branches
        .insert("artidezi/task".into(), head.0.clone());
    forge
        .close_merge_request("org/app", &expected, "Superseded.")
        .unwrap();
    assert_eq!(
        forge
            .get_merge_request("org/app", proposal.number)
            .unwrap()
            .state,
        MergeRequestState::Closed
    );
    assert!(
        forge
            .close_merge_request("org/app", &expected, "Superseded.")
            .is_err()
    );
    assert!(
        fixture
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .all(|r| r.method == "GET" || !r.path.starts_with("/repos/org/app/pulls/33")),
        "the source is never written"
    );
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.comments.len(), 1);
    assert_eq!(state.comments[0]["number"], proposal.number);
    assert_eq!(state.comments[0]["body"], "Superseded.");
}

#[test]
fn workflow_push_uses_a_separate_single_repository_token() {
    let fixture = fixture();
    fixture.state.lock().unwrap().publication = true;
    let forge = fixture
        .forge()
        .with_publication_repositories(["org/app".into()].into())
        .unwrap();
    assert!(forge.git_push_workflow_credentials("org/app").is_err());
    fixture.state.lock().unwrap().workflow_permission = true;
    let ordinary = forge.git_push_credentials("org/app").unwrap().unwrap();
    let workflow = forge
        .git_push_workflow_credentials("org/app")
        .unwrap()
        .unwrap();
    assert_ne!(ordinary.token, workflow.token);
    assert!(forge.git_push_workflow_credentials("org/other").is_err());
    let state = fixture.state.lock().unwrap();
    let issued: Vec<_> = state
        .requests
        .iter()
        .filter(|request| request.path == "/app/installations/42/access_tokens")
        .map(|request| request.body.clone())
        .collect();
    assert_eq!(issued.len(), 2);
    assert_eq!(
        issued[0]["permissions"],
        crate::github::fixture::write_permissions()
    );
    assert_eq!(
        issued[1]["permissions"],
        crate::github::fixture::workflow_write_permissions()
    );
    assert_eq!(issued[1]["repositories"], serde_json::json!(["app"]));
}

#[test]
fn dry_run_rejects_overbroad_issued_token_even_when_installation_allows_writes() {
    let fixture = fixture();
    fixture.state.lock().unwrap().publication = true;
    fixture.state.lock().unwrap().overrides.insert("/app/installations/42/access_tokens".into(), Reply::new(201, json!({"token":"fixture-installation-token-overbroad", "expires_at":(Timestamp::now()+SignedDuration::from_hours(1)).to_rfc3339(), "permissions":crate::github::fixture::write_permissions(),"repositories":[{"full_name":"org/app"}]})));
    assert!(fixture.forge().verify_installation().is_err());
}

#[test]
fn a_push_racing_the_close_reopens_the_proposal_at_the_new_head() {
    for fail_reopen in [false, true] {
        let fixture = fixture();
        fixture.state.lock().unwrap().publication = true;
        let forge = fixture
            .forge()
            .with_publication_repositories(["org/app".into()].into())
            .unwrap();
        let head = CommitSha("c".repeat(40));
        let pushed = "d".repeat(40);
        fixture
            .state
            .lock()
            .unwrap()
            .branches
            .insert("artidezi/task".into(), head.0.clone());
        let proposal = forge
            .create_merge_request(
                "org/app",
                &NewMergeRequest {
                    title: "Adapt".into(),
                    body: "Adaptation".into(),
                    source_branch: "artidezi/task".into(),
                    target_branch: "main".into(),
                    draft: false,
                },
            )
            .unwrap();
        {
            let mut state = fixture.state.lock().unwrap();
            state.push_before_close = Some(pushed.clone());
            state.fail_reopen = fail_reopen;
        }
        let error = forge
            .close_merge_request(
                "org/app",
                &crate::ExpectedProposal {
                    number: proposal.number,
                    source_branch: "artidezi/task",
                    target_branch: "main",
                    head: &head,
                },
                "Superseded.",
            )
            .unwrap_err()
            .to_string();
        let current = forge.get_merge_request("org/app", proposal.number).unwrap();
        assert_eq!(current.head_commit.0, pushed);
        if fail_reopen {
            assert!(error.contains("could not be reopened"), "{error}");
            assert_eq!(current.state, MergeRequestState::Closed);
        } else {
            assert!(error.contains("reopened it"), "{error}");
            assert_eq!(current.state, MergeRequestState::Open);
        }
        assert_eq!(fixture.state.lock().unwrap().comments.len(), 1);
    }
}

#[test]
fn source_actions_without_checks_need_their_own_narrower_grant() {
    let fixture = fixture();
    fixture.state.lock().unwrap().publication = true;
    let head = CommitSha("a".repeat(40));
    let renovate = || -> SourceMergeAuthors {
        [("org/app".into(), "renovate[bot]".into())]
            .into_iter()
            .collect()
    };
    let forge = |without_checks: SourceActionsWithoutChecks| {
        fixture
            .forge()
            .with_publication_repositories(["org/app".into()].into())
            .unwrap()
            .with_source_actions(["org/app".into()].into(), renovate())
            .unwrap()
            .with_source_actions_without_checks(without_checks)
            .unwrap()
    };
    let both = || SourceActionsWithoutChecks {
        approvals: renovate(),
        merges: renovate(),
    };
    let writes = || {
        fixture
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| r.method != "GET" && !r.path.starts_with("/app/"))
            .count()
    };

    // Skipped and failed checks never qualify, whatever the grant.
    for conclusion in ["skipped", "failure", "running"] {
        fixture.state.lock().unwrap().conclusion = conclusion.into();
        let forge = forge(both());
        assert!(
            forge
                .create_approval_review("org/app", 33, &head, "Approve")
                .is_err()
        );
        assert!(
            forge
                .merge("org/app", 33, &head, MergeMethod::Merge)
                .is_err()
        );
    }
    // No checks at all: refused without the grant.
    fixture.state.lock().unwrap().conclusion = "none".into();
    let plain = forge(SourceActionsWithoutChecks::default());
    assert!(
        plain
            .create_approval_review("org/app", 33, &head, "Approve")
            .is_err()
    );
    assert!(
        plain
            .merge("org/app", 33, &head, MergeMethod::Merge)
            .is_err()
    );
    assert_eq!(writes(), 0);
    // A grant for another author grants nothing for this one.
    let elsewhere = || -> SourceMergeAuthors {
        [("org/app".to_owned(), "someone-else".to_owned())]
            .into_iter()
            .collect()
    };
    let other = forge(SourceActionsWithoutChecks {
        approvals: elsewhere(),
        merges: elsewhere(),
    });
    assert!(
        other
            .create_approval_review("org/app", 33, &head, "Approve")
            .is_err()
    );
    assert!(
        other
            .merge("org/app", 33, &head, MergeMethod::Merge)
            .is_err()
    );
    assert_eq!(writes(), 0);
    // An approval grant does not extend to merging.
    let approve_only = forge(SourceActionsWithoutChecks {
        approvals: renovate(),
        merges: Default::default(),
    });
    approve_only
        .create_approval_review("org/app", 33, &head, "Approve")
        .unwrap();
    assert!(
        approve_only
            .merge("org/app", 33, &head, MergeMethod::Merge)
            .is_err()
    );
    forge(both())
        .merge("org/app", 33, &head, MergeMethod::Merge)
        .unwrap();
    assert!(fixture.state.lock().unwrap().merged);
    // The grant needs publication authority for its repositories.
    assert!(
        fixture
            .forge()
            .with_source_actions_without_checks(both())
            .is_err()
    );
}

#[test]
fn out_of_band_actions_runs_do_not_decide_pull_request_checks() {
    use serde_json::Value;
    let head = "a".repeat(40);
    let check_runs =
        format!("/repos/org/app/commits/{head}/check-runs?filter=latest&per_page=100&page=1");
    let workflow_runs = format!("/repos/org/app/actions/runs?head_sha={head}&per_page=100&page=1");
    let check = |id: u64, name: &str, conclusion: &str, suite: u64| {
        json!({"id":id,"name":name,"status":"completed","conclusion":conclusion,"head_sha":head,
            "app":{"slug":"github-actions"},"check_suite":{"id":suite}})
    };
    let workflow = |id: u64, event: &str, suite: u64| {
        json!({"id":id,"head_sha":head,"event":event,"check_suite_id":suite,
            "repository":{"full_name":"org/app"}})
    };
    let fixture = fixture();
    let forge = fixture.forge();
    let read = |runs: Vec<Value>, workflows: Vec<Value>, actions: bool| {
        let mut state = fixture.state.lock().unwrap();
        state.actions_permission = actions;
        state.overrides.insert(
            check_runs.clone(),
            Reply::new(200, json!({"total_count":runs.len(),"check_runs":runs})),
        );
        state.overrides.insert(
            workflow_runs.clone(),
            Reply::new(
                200,
                json!({"total_count":workflows.len(),"workflow_runs":workflows}),
            ),
        );
        drop(state);
        forge.get_merge_request("org/app", 33).unwrap()
    };

    let events = vec![
        workflow(11, "pull_request", 101),
        workflow(12, "workflow_dispatch", 102),
    ];
    // Without Actions read permission the event is unknown, so every run still counts. This is
    // checked first because the fixture caches an issued Actions token.
    let current = read(
        vec![
            check(1, "Run prek hooks", "success", 101),
            check(2, "renovate", "failure", 102),
        ],
        events.clone(),
        false,
    );
    assert_eq!(current.checks, ChecksState::Failure);

    // A maintainer dispatched a workflow on the source branch and the environment rejected it;
    // the pull request's own checks passed.
    let pull_request_and_dispatch = vec![
        check(1, "Run prek hooks", "success", 101),
        check(2, "renovate", "failure", 102),
    ];
    let current = read(pull_request_and_dispatch, events.clone(), true);
    assert_eq!(current.checks, ChecksState::Success);
    let names: Vec<_> = current
        .check_results
        .unwrap()
        .into_iter()
        .map(|result| result.name)
        .collect();
    assert_eq!(names, ["Run prek hooks"]);

    // Failures from the pull request's own runs still block.
    let current = read(
        vec![
            check(1, "Run prek hooks", "failure", 101),
            check(2, "renovate", "success", 102),
        ],
        events,
        true,
    );
    assert_eq!(current.checks, ChecksState::Failure);

    // An out-of-band success cannot stand in for missing pull request checks.
    let current = read(
        vec![check(3, "nightly", "success", 103)],
        vec![workflow(13, "schedule", 103)],
        true,
    );
    assert_eq!(current.checks, ChecksState::Absent);

    // A partial workflow-run listing is an error, never a guess.
    fixture.state.lock().unwrap().overrides.insert(
        workflow_runs.clone(),
        Reply::new(
            200,
            json!({"total_count":2,"workflow_runs":[workflow(12, "workflow_dispatch", 102)]}),
        ),
    );
    assert!(forge.get_merge_request("org/app", 33).is_err());
}

#[test]
fn only_outages_and_rate_limits_are_temporary() {
    let path = "/repos/org/app/branches/main";
    let failure = |reply: Reply| {
        let fixture = fixture();
        let forge = fixture.forge();
        fixture
            .state
            .lock()
            .unwrap()
            .overrides
            .insert(path.into(), reply);
        forge.branch_head("org/app", "main").unwrap_err()
    };
    for status in [408, 500, 502, 503, 504] {
        let error = failure(Reply::new(status, json!({})));
        assert!(matches!(error, ForgeError::Temporary(_)), "{error}");
        assert!(error.is_temporary());
    }
    for status in [401, 403, 404, 405, 409, 422] {
        let error = failure(Reply::new(status, json!({"message":"Forbidden"})));
        assert!(!error.is_temporary(), "{status}: {error}");
    }
    let mut limited = Reply::new(403, json!({}));
    limited.headers.insert("retry-after".into(), "90".into());
    for reply in [
        limited,
        Reply::new(429, json!({})),
        Reply::new(
            403,
            json!({"message":"You have exceeded a secondary rate limit."}),
        ),
    ] {
        assert!(failure(reply).is_temporary());
    }
    let fixture = fixture();
    let forge = fixture.forge();
    drop(fixture);
    let error = forge.branch_head("org/app", "main").unwrap_err();
    assert!(error.is_temporary(), "unreachable: {error}");
}

#[test]
fn observation_needs_issues_read_and_lists_conditionally() {
    let fixture = fixture();
    let forge = fixture.forge();
    let since: Timestamp = "2026-01-01T00:00:00.5Z".parse().unwrap();
    // Without Issues: Read the installation cannot observe: unsupported, not a failure to retry.
    let error = forge.list_threads("org/app", Some(since)).unwrap_err();
    assert!(matches!(error, ForgeError::Unsupported(_)), "{error}");

    let issue = |number: u64, login: &str, kind: &str| {
        json!({"number": number, "title": "Crash", "body": null,
            "user": {"login": login, "type": kind}, "state": "open",
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z",
            "closed_at": null, "comments": 1, "draft": true,
            "pull_request": {"url": "x", "merged_at": null}})
    };
    {
        let mut state = fixture.state.lock().unwrap();
        state.issues_permission = true;
        state.overrides.insert(
            "/repos/org/app/issues?state=all&since=2026-01-01T00:00:00Z&per_page=100&page=1".into(),
            Reply::new(
                200,
                json!([issue(7, "renovate[bot]", "Bot"), issue(8, "ann", "User")]),
            ),
        );
        state.overrides.insert(
            "/repos/org/app/issues/comments?since=2026-01-01T00:00:00Z&per_page=100&page=1".into(),
            Reply::new(
                200,
                json!([{"id": 5, "user": {"login": "bob", "type": "User"},
                    "created_at": "2026-01-03T00:00:00Z", "updated_at": "2026-01-03T00:00:00Z",
                    "issue_url": "https://api.github.com/repos/org/app/issues/8"}]),
            ),
        );
    }
    let threads = forge.list_threads("org/app", Some(since)).unwrap();
    assert_eq!(threads.len(), 2);
    assert!(threads[0].author.bot && threads[0].pull_request && threads[0].draft);
    assert!(!threads[1].author.bot);
    let comments = forge.list_comments_since("org/app", since).unwrap();
    assert_eq!((comments[0].number, comments[0].id), (8, 5));
    // The same unchanged listing again is answered from the cache.
    forge.list_threads("org/app", Some(since)).unwrap();
    let state = fixture.state.lock().unwrap();
    assert!(state.not_modified >= 1);
    assert!(
        state
            .requests
            .iter()
            .filter(|r| r.method == "POST")
            .all(|r| r.body["permissions"] == crate::github::fixture::observation_permissions()),
        "observation tokens are narrow"
    );
}

#[test]
fn observation_reads_a_pull_request_target_without_its_checks() {
    let fixture = fixture();
    let forge = fixture.forge();
    fixture.state.lock().unwrap().issues_permission = true;
    assert_eq!(forge.pull_request_target("org/app", 33).unwrap(), "main");
    let state = fixture.state.lock().unwrap();
    let reads: Vec<&str> = state
        .requests
        .iter()
        .filter(|r| r.method == "GET" && r.path.starts_with("/repos/"))
        .map(|r| r.path.as_str())
        .collect();
    // The repository identity check every read makes, and the pull request once.
    assert_eq!(reads, vec!["/repos/org/app", "/repos/org/app/pulls/33"]);
    assert!(
        state
            .requests
            .iter()
            .filter(|r| r.method == "POST")
            .all(|r| r.body["permissions"] == crate::github::fixture::observation_permissions()),
        "read with the observation token"
    );
}

fn new_issue(n: u64) -> NewIssue {
    NewIssue {
        title: format!("Replace deprecated setting {n}"),
        body: format!("Details\n\n<!-- artidezi:improvement:attempt:{n} -->"),
        label: "artidezi-improvement".into(),
    }
}

#[test]
fn issue_writes_use_their_own_token_only_where_granted() {
    let fixture = fixture();
    let ungranted = fixture.forge();
    assert!(!ungranted.issue_writes_allowed_for("org/app"));
    assert!(ungranted.create_issue("org/app", &new_issue(1)).is_err());
    // Repositories outside the binding cannot be granted.
    assert!(
        fixture
            .forge()
            .with_issue_writes(["org/other".to_owned()].into_iter().collect())
            .is_err()
    );
    let forge = fixture
        .forge()
        .with_issue_writes(["Org/App".to_owned()].into_iter().collect())
        .unwrap();
    assert!(forge.issue_writes_allowed_for("org/app"));
    // Without Issues: Write on the installation, neither the preflight nor a write gets a token.
    assert!(forge.verify_installation().is_err());
    assert!(forge.create_issue("org/app", &new_issue(1)).is_err());
    assert!(fixture.state.lock().unwrap().issues.is_empty());

    fixture.state.lock().unwrap().issue_write_permission = true;
    forge.verify_installation().unwrap();
    // No publication grant: issue writes never need Contents or Pull requests write.
    assert!(!forge.writes_allowed_for("org/app"));
    assert!(forge.git_push_credentials("org/app").is_err());
    let opened = forge.create_issue("org/app", &new_issue(1)).unwrap();
    assert_eq!(opened.author.login, "artidezi-fixture[bot]");
    assert!(opened.has_label("artidezi-improvement") && opened.state == IssueState::Open);
    let comment = forge
        .comment_on_issue("org/app", opened.number, "New evidence")
        .unwrap();
    assert_eq!(
        forge
            .list_issue_comments("org/app", opened.number, None)
            .unwrap(),
        vec![comment]
    );
    let closed = forge.close_issue("org/app", opened.number).unwrap();
    assert!(matches!(closed.state, IssueState::Closed { .. }));
    // Closing a closed issue writes nothing.
    let writes = |state: &crate::github::fixture::State| {
        state
            .requests
            .iter()
            .filter(|r| r.method != "GET" && r.path.starts_with("/repos/"))
            .count()
    };
    let before = writes(&fixture.state.lock().unwrap());
    forge.close_issue("org/app", opened.number).unwrap();
    assert_eq!(writes(&fixture.state.lock().unwrap()), before);
    // The fixture asserts that every issue write used an Issues-write-only token.
    let state = fixture.state.lock().unwrap();
    assert!(
        state
            .token_permissions
            .values()
            .any(|p| *p == crate::github::fixture::issue_write_permissions())
    );
    assert!(
        !state
            .token_permissions
            .values()
            .any(|p| *p == crate::github::fixture::write_permissions())
    );
}

#[test]
fn issue_rate_limits_never_hold_up_pull_request_requests() {
    let fixture = fixture();
    fixture.state.lock().unwrap().issue_write_permission = true;
    let forge = fixture
        .forge()
        .with_issue_writes(["org/app".to_owned()].into_iter().collect())
        .unwrap();
    let retry = (Timestamp::now() + SignedDuration::from_mins(10)).unix_seconds();
    let mut reply = Reply::new(
        403,
        json!({"message": "You have exceeded a secondary rate limit"}),
    );
    reply
        .headers
        .insert("x-ratelimit-reset".into(), retry.to_string());
    fixture
        .state
        .lock()
        .unwrap()
        .overrides
        .insert("/repos/org/app/issues".into(), reply);
    assert!(matches!(
        forge.create_issue("org/app", &new_issue(1)),
        Err(ForgeError::RetryAfter {
            cause: RetryCause::RateLimit,
            ..
        })
    ));
    // Only the issue lane waits; pull request work goes on.
    assert!(forge.issue_retry_after().unwrap().unix_seconds() >= retry);
    assert_eq!(forge.retry_after(), None);
    forge.get_merge_request("org/app", 33).unwrap();
    let count = fixture.state.lock().unwrap().requests.len();
    assert!(matches!(
        forge.list_open_issues_with_label("org/app", "artidezi-improvement"),
        Err(ForgeError::RetryAfter {
            cause: RetryCause::Backoff,
            ..
        })
    ));
    assert_eq!(fixture.state.lock().unwrap().requests.len(), count);

    // The issue lane still waits for the pull request lane's backoff, without taking it over.
    let fixture = self::fixture();
    let forge = fixture.forge();
    let mut reply = Reply::new(429, json!({}));
    reply.headers.insert("retry-after".into(), "600".into());
    fixture
        .state
        .lock()
        .unwrap()
        .overrides
        .insert("/repos/org/app/pulls/33".into(), reply);
    assert!(forge.get_merge_request("org/app", 33).is_err());
    assert!(forge.retry_after().is_some());
    let count = fixture.state.lock().unwrap().requests.len();
    assert!(matches!(
        forge.list_open_issues_with_label("org/app", "artidezi-improvement"),
        Err(ForgeError::RetryAfter {
            cause: RetryCause::Backoff,
            ..
        })
    ));
    assert_eq!(fixture.state.lock().unwrap().requests.len(), count);
    assert_eq!(forge.issue_retry_after(), None);
}

#[test]
fn improvement_reporting_reads_pull_requests_on_its_own_lane() {
    let fixture = fixture();
    let forge = fixture.forge();
    let lane = crate::improvement_client(&forge, crate::Deadline::NONE);
    // Its own token, renewed through the lane, and no checks.
    let pull = lane.get_merge_request("org/app", 33).unwrap();
    assert_eq!(pull.check_results, None);
    assert_eq!(fixture.state.lock().unwrap().issued, 1);
    assert!(
        fixture
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .all(|r| !r.path.contains("/status") && !r.path.contains("/check-runs"))
    );
    forge.get_merge_request("org/app", 33).unwrap();
    assert_eq!(fixture.state.lock().unwrap().issued, 2);

    // A rate limit of a delivery check sets only the lane's backoff.
    let retry = (Timestamp::now() + SignedDuration::from_mins(10)).unix_seconds();
    let mut reply = Reply::new(
        403,
        json!({"message": "You have exceeded a secondary rate limit"}),
    );
    reply
        .headers
        .insert("x-ratelimit-reset".into(), retry.to_string());
    let reviews = "/repos/org/app/pulls/33/reviews?per_page=100&page=1";
    fixture
        .state
        .lock()
        .unwrap()
        .overrides
        .insert(reviews.into(), reply);
    assert!(matches!(
        lane.list_reviews("org/app", 33),
        Err(ForgeError::RetryAfter {
            cause: RetryCause::RateLimit,
            ..
        })
    ));
    assert_eq!(forge.retry_after(), None);
    assert!(forge.issue_retry_after().unwrap().unix_seconds() >= retry);
    // Pull request work goes on, while the lane waits without sending anything.
    fixture.state.lock().unwrap().overrides.remove(reviews);
    forge.list_reviews("org/app", 33).unwrap();
    let count = fixture.state.lock().unwrap().requests.len();
    for result in [
        lane.get_merge_request("org/app", 33).map(drop),
        lane.proposals_for_branch("org/app", "artidezi/x").map(drop),
    ] {
        assert!(matches!(
            result,
            Err(ForgeError::RetryAfter {
                cause: RetryCause::Backoff,
                ..
            })
        ));
    }
    assert_eq!(fixture.state.lock().unwrap().requests.len(), count);

    // A passed deadline sends nothing, not even a token renewal.
    let fixture = self::fixture();
    let forge = fixture.forge();
    let lane = crate::improvement_client(&forge, crate::Deadline::at(std::time::Instant::now()));
    assert!(matches!(
        lane.list_reviews("org/app", 33),
        Err(ForgeError::DeadlineExceeded)
    ));
    assert!(fixture.state.lock().unwrap().requests.is_empty());
}

#[test]
fn issue_writes_refuse_issues_artidezi_did_not_open_and_dropped_labels() {
    let fixture = fixture();
    {
        let mut state = fixture.state.lock().unwrap();
        state.issue_write_permission = true;
        state.issues.insert(
            7,
            json!({"number":7,"html_url":"https://github.com/org/app/issues/7","title":"Debt","body":"x",
                "user":{"login":"ann","type":"User"},"state":"open","labels":[{"name":"artidezi-improvement"}],
                "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","closed_at":null}),
        );
    }
    let forge = fixture
        .forge()
        .with_issue_writes(["org/app".to_owned()].into_iter().collect())
        .unwrap();
    assert!(forge.comment_on_issue("org/app", 7, "Hi").is_err());
    assert!(forge.close_issue("org/app", 7).is_err());
    assert!(fixture.state.lock().unwrap().issue_comments.is_empty());
    assert_eq!(fixture.state.lock().unwrap().issues[&7]["state"], "open");
    // A receipt without the label means GitHub dropped it: not the requested issue.
    fixture.state.lock().unwrap().drop_issue_labels = true;
    assert!(forge.create_issue("org/app", &new_issue(1)).is_err());
}

#[test]
fn issue_listings_are_complete_and_reads_tell_states_apart() {
    let fixture = fixture();
    fixture.state.lock().unwrap().issue_write_permission = true;
    let forge = fixture
        .forge()
        .with_issue_writes(["org/app".to_owned()].into_iter().collect())
        .unwrap();
    let planned = Timestamp::now() - SignedDuration::from_secs(2);
    let opened: Vec<u64> = (1..=101)
        .map(|n| forge.create_issue("org/app", &new_issue(n)).unwrap().number)
        .collect();
    // A labelled pull request in the listing is not an issue.
    fixture.state.lock().unwrap().issues.insert(
        999,
        json!({"number":999,"title":"Fix","body":"","user":{"login":"ann","type":"User"},"state":"open",
            "labels":[{"name":"artidezi-improvement"}],"created_at":"2026-01-01T00:00:00Z",
            "updated_at":"2026-01-01T00:00:00Z","closed_at":null,"pull_request":{"url":"x"}}),
    );
    let listed = forge
        .list_open_issues_with_label("org/app", "artidezi-improvement")
        .unwrap();
    assert_eq!(
        listed.iter().map(|i| i.number).collect::<Vec<_>>(),
        opened,
        "both pages, without the pull request"
    );
    let found = forge
        .find_own_issues_with_marker(
            "org/app",
            "<!-- artidezi:improvement:attempt:7 -->",
            planned,
        )
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].title, "Replace deprecated setting 7");

    forge.close_issue("org/app", opened[0]).unwrap();
    assert!(matches!(
        forge.get_issue("org/app", opened[0]).unwrap(),
        IssueLookup::Found(Issue {
            state: IssueState::Closed { .. },
            ..
        })
    ));
    assert_eq!(forge.get_issue("org/app", 5000).unwrap(), IssueLookup::Gone);
    {
        let mut state = fixture.state.lock().unwrap();
        state.overrides.insert(
            "/repos/org/app/issues/6000".into(),
            Reply::new(410, json!({"message":"This issue was deleted"})),
        );
        state.overrides.insert(
            "/repos/org/app/issues/6001".into(),
            Reply::new(301, json!({"message":"Moved Permanently"})),
        );
    }
    assert_eq!(forge.get_issue("org/app", 6000).unwrap(), IssueLookup::Gone);
    assert_eq!(forge.get_issue("org/app", 6001).unwrap(), IssueLookup::Gone);
    // With issues disabled GitHub answers 410 for existing issues and for the listing alike, and
    // 404 when the issues are not readable: a missing issue then proves nothing.
    for (status, message) in [
        (410, "Issues are disabled for this repo"),
        (404, "Not Found"),
    ] {
        let mut state = fixture.state.lock().unwrap();
        state.overrides.insert(
            "/repos/org/app/issues?state=all&per_page=1&page=1".into(),
            Reply::new(status, json!({ "message": message })),
        );
        state.overrides.insert(
            format!("/repos/org/app/issues/{}", opened[1]),
            Reply::new(status, json!({ "message": message })),
        );
        drop(state);
        for number in [opened[1], 5000, 6000] {
            assert!(
                matches!(
                    forge.get_issue("org/app", number).unwrap(),
                    IssueLookup::Inaccessible(_)
                ),
                "{status} #{number}"
            );
        }
    }
    {
        let mut state = fixture.state.lock().unwrap();
        state
            .overrides
            .remove("/repos/org/app/issues?state=all&per_page=1&page=1");
        state
            .overrides
            .remove(&format!("/repos/org/app/issues/{}", opened[1]));
    }
    // A refusal comes last: it backs the client off.
    fixture.state.lock().unwrap().overrides.insert(
        "/repos/org/app/issues/6002".into(),
        Reply::new(
            403,
            json!({"message":"Resource not accessible by integration"}),
        ),
    );
    assert!(matches!(
        forge.get_issue("org/app", 6002).unwrap(),
        IssueLookup::Inaccessible(_)
    ));
    // Reads use the observation token, never the issue-write one.
    let state = fixture.state.lock().unwrap();
    for request in state
        .requests
        .iter()
        .filter(|r| r.method == "GET" && r.path.starts_with("/repos/org/app/issues"))
    {
        let token = request.headers["authorization"]
            .strip_prefix("Bearer ")
            .unwrap();
        assert_eq!(
            state.token_permissions[token],
            crate::github::fixture::observation_permissions()
        );
    }
}

#[test]
fn paged_issue_listings_start_over_when_an_earlier_page_changes() {
    let fixture = fixture();
    fixture.state.lock().unwrap().issue_write_permission = true;
    let forge = fixture
        .forge()
        .with_issue_writes(["org/app".to_owned()].into_iter().collect())
        .unwrap();
    let opened: Vec<u64> = (1..=102)
        .map(|n| forge.create_issue("org/app", &new_issue(n)).unwrap().number)
        .collect();
    let listing_requests = |state: &crate::github::fixture::State| {
        state
            .requests
            .iter()
            .filter(|r| r.path.starts_with("/repos/org/app/issues?"))
            .count()
    };
    let list = || forge.list_open_issues_with_label("org/app", "artidezi-improvement");

    // The first issue closes before page two is served: page two shifts by one, so a listing
    // that trusted it would miss the 101st issue.
    fixture
        .state
        .lock()
        .unwrap()
        .close_before_issue_page
        .push((2, opened[0]));
    let before = listing_requests(&fixture.state.lock().unwrap());
    let listed: Vec<u64> = list().unwrap().iter().map(|i| i.number).collect();
    assert_eq!(listed, opened[1..]);
    // Pages 1, 2, page 1 again (changed), then 1, 2 and both again (unchanged).
    let state = fixture.state.lock().unwrap();
    assert_eq!(listing_requests(&state) - before, 7);
    drop(state);

    // The same, but the issue is reopened before page one is read again: page one lists the
    // same issues as before, yet its version moved with the issue's `updated_at`.
    {
        let mut state = fixture.state.lock().unwrap();
        let next = state.issue_listings;
        state.set_before_issue_listing =
            vec![(next + 2, opened[0], false), (next + 3, opened[0], true)];
    }
    let listed: Vec<u64> = list().unwrap().iter().map(|i| i.number).collect();
    assert_eq!(listed, opened);

    // A constant-count swap, reversed before validation: the first issue closes and a closed
    // tail issue opens before page two, which then omits the 101st issue while its count stays
    // the same; both changes are undone before the pages are read again.
    let tail = forge
        .create_issue("org/app", &new_issue(103))
        .unwrap()
        .number;
    {
        let mut state = fixture.state.lock().unwrap();
        state.issues.get_mut(&tail).unwrap()["state"] = serde_json::json!("closed");
        state.issues.get_mut(&opened[0]).unwrap()["state"] = serde_json::json!("open");
        let next = state.issue_listings;
        state.set_before_issue_listing = vec![
            (next + 2, opened[0], false),
            (next + 2, tail, true),
            (next + 3, opened[0], true),
            (next + 3, tail, false),
        ];
    }
    let listed: Vec<u64> = list().unwrap().iter().map(|i| i.number).collect();
    assert_eq!(listed, opened);

    // An unchanged earlier page is answered with 304.
    let not_modified = fixture.state.lock().unwrap().not_modified;
    assert_eq!(list().unwrap().len(), opened.len());
    assert!(fixture.state.lock().unwrap().not_modified > not_modified);

    // A listing that keeps changing is a temporary error, never an incomplete listing. Enough
    // issues keep it at two pages throughout.
    for n in 104..=106 {
        forge.create_issue("org/app", &new_issue(n)).unwrap();
    }
    fixture.state.lock().unwrap().close_before_issue_page =
        opened[1..4].iter().map(|number| (2, *number)).collect();
    assert!(matches!(list(), Err(ForgeError::Temporary(_))));

    // A single page needs no second request.
    let single = self::fixture();
    single.state.lock().unwrap().issue_write_permission = true;
    let forge = single
        .forge()
        .with_issue_writes(["org/app".to_owned()].into_iter().collect())
        .unwrap();
    forge.create_issue("org/app", &new_issue(1)).unwrap();
    forge
        .list_open_issues_with_label("org/app", "artidezi-improvement")
        .unwrap();
    assert_eq!(listing_requests(&single.state.lock().unwrap()), 1);
}

#[test]
fn closed_issue_listings_keep_issues_closed_since_and_stay_complete() {
    let fixture = fixture();
    fixture.state.lock().unwrap().issue_write_permission = true;
    let forge = fixture
        .forge()
        .with_issue_writes(["org/app".to_owned()].into_iter().collect())
        .unwrap();
    let since = Timestamp::now() - SignedDuration::from_secs(60);
    let opened: Vec<u64> = (1..=103)
        .map(|n| forge.create_issue("org/app", &new_issue(n)).unwrap().number)
        .collect();
    for number in &opened[..102] {
        forge.close_issue("org/app", *number).unwrap();
    }
    {
        let mut state = fixture.state.lock().unwrap();
        // Closed before `since` but updated after it, as a later comment would: left out.
        state.issues.get_mut(&opened[1]).unwrap()["closed_at"] = json!("2026-01-01T00:00:00Z");
        // Closed and last updated before `since`: not even listed.
        let old = state.issues.get_mut(&opened[2]).unwrap();
        old["closed_at"] = json!("2026-01-01T00:00:00Z");
        old["updated_at"] = json!("2026-01-01T00:00:00Z");
        // Closed without the label.
        state.issues.get_mut(&opened[3]).unwrap()["labels"] = json!([]);
        // Reopened between the first two page requests: page two shifts, so the read starts over.
        let next = state.issue_listings;
        state.set_before_issue_listing = vec![(next + 2, opened[0], true)];
    }
    let listed: Vec<u64> = forge
        .list_closed_issues_with_label("org/app", "artidezi-improvement", since)
        .unwrap()
        .iter()
        .map(|issue| issue.number)
        .collect();
    assert_eq!(listed, opened[4..102]);
    let state = fixture.state.lock().unwrap();
    let paths: Vec<&str> = state
        .requests
        .iter()
        .filter(|r| r.path.starts_with("/repos/org/app/issues?"))
        .map(|r| r.path.as_str())
        .collect();
    assert!(paths.iter().all(|path| {
        // The cutoff is the start of its UTC day, so the URL stays the same all day.
        path.contains("state=closed&labels=artidezi-improvement&since=")
            && path.contains("T00:00:00Z&sort=created&direction=asc")
    }));
    // Pages 1, 2, page 1 again (changed), then 1, 2 and both again (unchanged).
    assert_eq!(paths.len(), 7);
}

#[test]
fn the_latest_issue_comments_are_read_from_the_last_pages_only() {
    let fixture = fixture();
    fixture.state.lock().unwrap().issue_write_permission = true;
    let forge = fixture
        .forge()
        .with_issue_writes(["org/app".to_owned()].into_iter().collect())
        .unwrap();
    let opened = forge.create_issue("org/app", &new_issue(1)).unwrap();
    let latest = forge
        .latest_issue_comments("org/app", opened.number, 20)
        .unwrap();
    assert_eq!((latest.comments.len(), latest.total), (0, 0));
    for n in 1..=45 {
        forge
            .comment_on_issue("org/app", opened.number, &format!("Comment {n}"))
            .unwrap();
    }
    fixture.state.lock().unwrap().issue_comment_reads.clear();
    let latest = forge
        .latest_issue_comments("org/app", opened.number, 20)
        .unwrap();
    assert_eq!(latest.total, 45);
    let bodies: Vec<String> = latest.comments.into_iter().map(|c| c.body).collect();
    assert_eq!(
        bodies,
        (26..=45)
            .map(|n| format!("Comment {n}"))
            .collect::<Vec<_>>()
    );
    // Pages of 20: the last holds 5, the one before the other 15. The first is never read.
    let number = opened.number;
    assert_eq!(
        fixture.state.lock().unwrap().issue_comment_reads,
        [3, 2]
            .map(|page| format!("/repos/org/app/issues/{number}/comments?per_page=20&page={page}"))
    );
    // A full last page needs no other.
    for n in 46..=60 {
        forge
            .comment_on_issue("org/app", opened.number, &format!("Comment {n}"))
            .unwrap();
    }
    fixture.state.lock().unwrap().issue_comment_reads.clear();
    let latest = forge
        .latest_issue_comments("org/app", opened.number, 20)
        .unwrap();
    assert_eq!(latest.total, 60);
    assert_eq!(latest.comments[0].body, "Comment 41");
    assert_eq!(fixture.state.lock().unwrap().issue_comment_reads.len(), 1);
}

#[test]
fn a_stop_during_a_writes_own_reads_or_token_renewal_sends_no_write() {
    let fixture = fixture();
    fixture.state.lock().unwrap().issue_write_permission = true;
    let forge = fixture
        .forge()
        .with_issue_writes(["org/app".to_owned()].into_iter().collect())
        .unwrap();
    // Stops once the fixture received a request `is_stop` matches, after `since` requests.
    let stopping = |since: usize, is_stop: fn(&crate::github::fixture::Request) -> bool| {
        let state = fixture.state.clone();
        crate::Deadline::at(std::time::Instant::now() + std::time::Duration::from_secs(30))
            .with_stop(move || state.lock().unwrap().requests[since..].iter().any(is_stop))
    };
    let writes = |since: usize| {
        fixture.state.lock().unwrap().requests[since..]
            .iter()
            .filter(|r| r.method != "GET" && !r.path.starts_with("/app"))
            .count()
    };

    // Stopped while the issue-write token is renewed: the issue is not created.
    let since = fixture.state.lock().unwrap().requests.len();
    let lane = forge.lane(stopping(since, |r| r.path.ends_with("/access_tokens")));
    assert!(matches!(
        lane.create_issue("org/app", &new_issue(1)),
        Err(ForgeError::Stopped)
    ));
    assert_eq!(writes(since), 0);
    assert!(fixture.state.lock().unwrap().issues.is_empty());

    let number = forge.create_issue("org/app", &new_issue(1)).unwrap().number;
    // Stopped while the issue's ownership is read: no comment or close follows.
    for close in [false, true] {
        let since = fixture.state.lock().unwrap().requests.len();
        let lane = forge.lane(stopping(since, |r| {
            r.method == "GET" && r.path.starts_with("/repos/org/app/issues/")
        }));
        let result = if close {
            lane.close_issue("org/app", number).map(|_| ())
        } else {
            lane.comment_on_issue("org/app", number, "Hi").map(|_| ())
        };
        assert!(matches!(result, Err(ForgeError::Stopped)), "{result:?}");
        assert_eq!(writes(since), 0);
    }
    let state = fixture.state.lock().unwrap();
    assert!(state.issue_comments.is_empty());
    assert_eq!(state.issues[&number]["state"], "open");
}
