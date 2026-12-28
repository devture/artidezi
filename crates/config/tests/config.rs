// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

use artidezi_config::model::{DeliveryMode, ForgeProvider};
use artidezi_config::resolve::{ResolveError, TaskSelection};
use artidezi_config::{LoadError, parse};
use artidezi_contract::common::Outcome;

const VALID: &str = include_str!("fixtures/valid.yaml");

fn problems_of(text: &str) -> Vec<String> {
    match parse(text) {
        Err(LoadError::Invalid(problems)) => problems.into_iter().map(|p| p.0).collect(),
        Err(other) => panic!("expected validation problems, got {other}"),
        Ok(_) => vec![],
    }
}

#[test]
fn fixture_is_valid() {
    let config = parse(VALID).expect("fixture parses and validates");
    assert_eq!(config.projects.len(), 1);
    assert_eq!(config.agent_profiles.len(), 3);
}

#[test]
fn workers_are_listed_with_their_own_tokens() {
    let mut config = parse(VALID).unwrap();
    let pool = config.worker_pools.values_mut().next().unwrap();
    let worker = pool.workers.values().next().unwrap().clone();
    pool.workers.insert("second".into(), worker);
    assert!(
        artidezi_config::validate(&config)
            .iter()
            .any(|problem| problem.to_string().contains("another worker"))
    );

    let pool = config.worker_pools.values_mut().next().unwrap();
    pool.workers.remove("second");
    pool.workers.values_mut().next().unwrap().token_ref = config.instance.admin_token_ref.clone();
    assert!(
        artidezi_config::validate(&config)
            .iter()
            .any(|problem| problem.to_string().contains("admin API"))
    );

    let pool = config.worker_pools.values_mut().next().unwrap();
    pool.workers.clear();
    assert!(
        artidezi_config::validate(&config)
            .iter()
            .any(|problem| problem.to_string().contains("workers must not be empty"))
    );
}

#[test]
fn lost_execution_retries_are_opt_in_and_bounded() {
    let mut config = parse(VALID).unwrap();
    assert!(
        config
            .worker_pools
            .values()
            .all(|p| p.lost_attempt_retries == 0)
    );
    config
        .worker_pools
        .values_mut()
        .next()
        .unwrap()
        .lost_attempt_retries = 2;
    assert!(artidezi_config::validate(&config).is_empty());
    config
        .worker_pools
        .values_mut()
        .next()
        .unwrap()
        .lost_attempt_retries = 4;
    assert!(
        artidezi_config::validate(&config)
            .iter()
            .any(|p| p.0.contains("lost_attempt_retries"))
    );
}

#[test]
fn transient_execution_retries_are_opt_in_and_bounded() {
    let mut config = parse(VALID).unwrap();
    assert!(
        config
            .worker_pools
            .values()
            .all(|p| p.transient_failure_retries == 0)
    );
    config
        .worker_pools
        .values_mut()
        .next()
        .unwrap()
        .transient_failure_retries = 5;
    assert!(artidezi_config::validate(&config).is_empty());
    config
        .worker_pools
        .values_mut()
        .next()
        .unwrap()
        .transient_failure_retries = 6;
    assert!(
        artidezi_config::validate(&config)
            .iter()
            .any(|p| p.0.contains("transient_failure_retries"))
    );
}

#[test]
fn instance_limits_have_defaults_and_reject_zero() {
    let mut config = artidezi_config::parse(VALID).unwrap();
    assert_eq!(
        config.instance.limits,
        artidezi_config::model::InstanceLimits::default()
    );
    config.instance.limits.git_fetch_timeout_seconds = 0;
    assert!(
        artidezi_config::validate(&config)
            .iter()
            .any(|p| p.0.contains("instance.limits"))
    );
}

#[test]
fn artifact_retention_is_opt_in_and_rejects_zero_durations() {
    let mut config = parse(VALID).unwrap();
    assert!(config.instance.artifact_retention.is_none());
    config.instance.artifact_retention = Some(artidezi_config::model::ArtifactRetention {
        completed_task_bundle_retention_seconds: 86400,
        orphan_grace_seconds: 86400,
        cleanup_interval_seconds: 3600,
    });
    assert!(artidezi_config::validate(&config).is_empty());
    config
        .instance
        .artifact_retention
        .as_mut()
        .unwrap()
        .orphan_grace_seconds = 0;
    assert!(
        artidezi_config::validate(&config)
            .iter()
            .any(|p| p.0.contains("artifact_retention"))
    );
}

#[test]
fn configured_ui_accounts_validate_grants_and_keep_initial_hash_out_of_output() {
    let hash = "$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let text = format!(
        "{VALID}\nui_access:\n  schema_version: 1\n  accounts:\n    alice:\n      display_name: Alice\n      initial_password_hash: '{hash}'\n      instance_admin: true\n      grants: {{acme-roles: read}}\n"
    );
    let config = parse(&text).unwrap();
    assert!(!format!("{config:?}").contains(hash));
    assert!(!serde_json::to_string(&config).unwrap().contains(hash));
    assert!(
        problems_of(&text.replace("acme-roles: read", "missing: read"))
            .iter()
            .any(|p| p.contains("unknown project"))
    );
    assert!(
        problems_of(&text.replace("instance_admin: true", "instance_admin: false"))
            .iter()
            .any(|p| p.contains("enabled instance administrator"))
    );
    assert!(
        problems_of(&text.replace(hash, "not-a-hash"))
            .iter()
            .any(|p| p.contains("invalid initial_password_hash"))
    );
    assert!(
        problems_of(&text.replace("m=19456", "m=1048576"))
            .iter()
            .any(|p| p.contains("invalid initial_password_hash"))
    );
    assert!(
        problems_of(&text.replace(hash, "$pbkdf2-sha256$600000$legacy$legacy"))
            .iter()
            .any(|p| p.contains("invalid initial_password_hash"))
    );
    assert!(
        problems_of(&text.replace(
            "ui_access:\n  schema_version: 1",
            "ui_access:\n  schema_version: 2"
        ))
        .iter()
        .any(|p| p.contains("ui_access.schema_version"))
    );
}

#[test]
fn discovery_is_optional_and_handlers_are_explicit_and_ordered() {
    use artidezi_config::model::{PullRequestAction, PullRequestDiscovery, PullRequestHandler};
    let mut config = parse(VALID).unwrap();
    let project_name = config.projects.keys().next().unwrap().clone();
    assert!(config.projects[&project_name].pull_requests.is_none());
    let source_id = config.projects[&project_name]
        .repositories
        .iter()
        .find(|(_, r)| r.agent_access == artidezi_contract::common::RepositoryAccess::ReadWrite)
        .unwrap()
        .0
        .clone();
    let handler = PullRequestHandler {
        adaptation_action: Default::default(),
        target_conflicts: Default::default(),
        safe_verdict_action: Default::default(),
        safe_verdict_checks: Default::default(),
        mode: Default::default(),
        id: "renovate".into(),
        agent_profile: None,
        authors: Some(vec!["renovate[bot]".into()]),
        author_regex: None,
        title_regex: None,
        catch_all: false,
        action: PullRequestAction::Assess,
        wait_for_checks_to_finish: true,
        require_successful_checks: false,
        ci_context: Default::default(),
        instructions: "Assess".into(),
    };
    let mut old_handler = serde_json::to_value(&handler).unwrap();
    old_handler
        .as_object_mut()
        .unwrap()
        .remove("wait_for_checks_to_finish");
    let restored: PullRequestHandler = serde_json::from_value(old_handler).unwrap();
    assert!(restored.wait_for_checks_to_finish);
    config
        .projects
        .get_mut(&project_name)
        .unwrap()
        .pull_requests = Some(PullRequestDiscovery {
        app_sources: Default::default(),
        poll_interval_seconds: 60,
        settle_seconds: 10,
        max_runs_per_pull_request: 3,
        max_active_tasks: 1,
        repositories: vec![source_id],
        ci_log_context: Default::default(),
        retries: Default::default(),
        handlers: vec![handler.clone()],
    });
    assert!(artidezi_config::validate(&config).is_empty());
    let retries = |yaml: &str| serde_json::from_str::<artidezi_config::model::Retries>(yaml);
    let defaults = retries("{}").unwrap().delivery;
    assert_eq!(
        (0..8)
            .map(|used| defaults.delay_seconds(used) / 60)
            .collect::<Vec<_>>(),
        [2, 4, 8, 16, 32, 60, 60, 60]
    );
    assert_eq!(defaults.delay_seconds(u32::MAX), 3600);
    for evaluation in [
        retries("{}").unwrap().failed,
        retries(r#"{"target_change":{}}"#).unwrap().target_change,
    ] {
        assert_eq!(
            (evaluation.max, evaluation.initial_delay_seconds),
            (1, 3600)
        );
    }
    let postponed = retries("{}").unwrap().retry_later;
    assert_eq!(
        (0..postponed.max)
            .map(|used| postponed.delay_seconds(used) / 3600)
            .collect::<Vec<_>>(),
        [1, 3, 9, 24]
    );
    let slow = postponed.slow;
    assert_eq!(
        (0..slow.max)
            .map(|used| slow.delay_seconds(used) / 86_400)
            .collect::<Vec<_>>(),
        [1, 2, 4, 7, 7, 7]
    );
    assert_eq!(slow.delay_seconds(u32::MAX), 7 * 86_400);
    let partial = retries(r#"{"retry_later":{"max":2}}"#).unwrap().retry_later;
    assert_eq!((partial.max, partial.multiplier), (2, 3));
    assert_eq!(partial.slow, slow);
    let partial = retries(r#"{"retry_later":{"slow":{"max":2}}}"#)
        .unwrap()
        .retry_later;
    assert_eq!((partial.max, partial.slow.max), (4, 2));
    assert_eq!(partial.slow.delay_seconds(0), 86_400);
    let fixed = retries(r#"{"retry_later":{"slow":{"delay_seconds":3600}}}"#)
        .unwrap()
        .retry_later
        .slow;
    assert_eq!(fixed.delay_seconds(0), 3600);
    assert_eq!(fixed.delay_seconds(5), 3600);
    let partial = retries(r#"{"delivery":{"max":0}}"#).unwrap().delivery;
    assert_eq!((partial.max, partial.initial_delay_seconds), (0, 120));
    assert!(retries(r#"{"delivery":{"delay":1}}"#).is_err());
    for (change, valid) in [
        (r#"{"delivery":{"max":0}}"#, true),
        (r#"{"delivery":{"max":21}}"#, false),
        (r#"{"delivery":{"initial_delay_seconds":1}}"#, false),
        (r#"{"delivery":{"multiplier":0}}"#, false),
        (r#"{"delivery":{"max_delay_seconds":60}}"#, false),
        (r#"{"delivery":{"max_delay_seconds":90000}}"#, false),
        (
            r#"{"failed":{"max":0},"target_change":{"max":5,"initial_delay_seconds":60}}"#,
            true,
        ),
        (r#"{"retry_later":{"max":0}}"#, true),
        (
            r#"{"retry_later":{"max":10,"max_delay_seconds":604800}}"#,
            true,
        ),
        (r#"{"retry_later":{"max":11}}"#, false),
        (r#"{"retry_later":{"slow":{"max":0}}}"#, true),
        (
            r#"{"retry_later":{"slow":{"max":52,"delay_seconds":2592000}}}"#,
            true,
        ),
        (r#"{"retry_later":{"slow":{"max":53}}}"#, false),
        (r#"{"retry_later":{"slow":{"delay_seconds":3600}}}"#, true),
        (r#"{"retry_later":{"slow":{"delay_seconds":3599}}}"#, false),
        (
            r#"{"retry_later":{"slow":{"delay_seconds":2592001}}}"#,
            false,
        ),
        (r#"{"retry_later":{"slow":{"multiplier":0}}}"#, false),
        (r#"{"retry_later":{"slow":{"multiplier":11}}}"#, false),
        (
            r#"{"retry_later":{"slow":{"initial_delay_seconds":3599}}}"#,
            false,
        ),
        (
            r#"{"retry_later":{"slow":{"max_delay_seconds":86399}}}"#,
            false,
        ),
        (
            r#"{"retry_later":{"slow":{"max_delay_seconds":2592001}}}"#,
            false,
        ),
        (r#"{"retry_later":{"multiplier":11}}"#, false),
        (r#"{"retry_later":{"initial_delay_seconds":59}}"#, false),
        (r#"{"retry_later":{"max_delay_seconds":3599}}"#, false),
        (r#"{"retry_later":{"max_delay_seconds":604801}}"#, false),
        (r#"{"failed":{"max":6}}"#, false),
        (r#"{"target_change":{"initial_delay_seconds":59}}"#, false),
        (
            r#"{"target_change":{"initial_delay_seconds":86401}}"#,
            false,
        ),
    ] {
        let mut changed = config.clone();
        changed
            .projects
            .get_mut(&project_name)
            .unwrap()
            .pull_requests
            .as_mut()
            .unwrap()
            .retries = retries(change).unwrap();
        assert_eq!(
            artidezi_config::validate(&changed).is_empty(),
            valid,
            "{change}"
        );
    }
    config
        .projects
        .get_mut(&project_name)
        .unwrap()
        .pull_requests
        .as_mut()
        .unwrap()
        .handlers[0]
        .agent_profile = Some("codex-cheap".into());
    assert!(artidezi_config::validate(&config).is_empty());
    config
        .projects
        .get_mut(&project_name)
        .unwrap()
        .pull_requests
        .as_mut()
        .unwrap()
        .handlers[0]
        .agent_profile = Some("ghost".into());
    assert!(
        artidezi_config::validate(&config)
            .iter()
            .any(|p| p.0.contains("not in allowed_agent_profiles"))
    );
    config
        .projects
        .get_mut(&project_name)
        .unwrap()
        .pull_requests
        .as_mut()
        .unwrap()
        .handlers[0]
        .agent_profile = None;
    assert!(!handler.matches_pull_request("a-human", "Update dependency to v2"));
    assert!(handler.matches_pull_request("renovate[bot]", "Update dependency to v2"));
    let mut title_scoped = handler.clone();
    title_scoped.title_regex = Some(r"^Update selected-package to v[0-9]+$".into());
    assert!(title_scoped.matches_pull_request("renovate[bot]", "Update selected-package to v2"));
    assert!(!title_scoped.matches_pull_request("renovate[bot]", "Update another-package to v2"));
    let mut unsupported_ci = config.clone();
    unsupported_ci
        .projects
        .get_mut(&project_name)
        .unwrap()
        .pull_requests
        .as_mut()
        .unwrap()
        .handlers[0]
        .ci_context
        .results = true;
    // The fixture's forge is Forgejo, which reports commit statuses; the fake forge reports none.
    assert!(
        artidezi_config::validate(&unsupported_ci).is_empty(),
        "{:?}",
        artidezi_config::validate(&unsupported_ci)
    );
    for forge in unsupported_ci.forges.values_mut() {
        forge.provider = artidezi_config::model::ForgeProvider::Fake;
    }
    assert!(
        artidezi_config::validate(&unsupported_ci)
            .iter()
            .any(|p| p.0.contains("CI result context requires GitHub or Forgejo"))
    );
    let mut unsafe_logs = config.clone();
    unsafe_logs
        .projects
        .get_mut(&project_name)
        .unwrap()
        .pull_requests
        .as_mut()
        .unwrap()
        .handlers[0]
        .ci_context
        .logs = true;
    assert!(
        artidezi_config::validate(&unsafe_logs)
            .iter()
            .any(|p| p.0.contains("CI logs require project"))
    );
    let discovery = unsafe_logs
        .projects
        .get_mut(&project_name)
        .unwrap()
        .pull_requests
        .as_mut()
        .unwrap();
    discovery.ci_log_context.permitted = true;
    discovery.handlers[0].ci_context.results = true;
    let mut missing_selector = config.clone();
    missing_selector
        .projects
        .get_mut(&project_name)
        .unwrap()
        .pull_requests
        .as_mut()
        .unwrap()
        .handlers[0]
        .authors = None;
    assert!(
        artidezi_config::validate(&missing_selector)
            .iter()
            .any(|p| p.0.contains("exactly one of authors, author_regex"))
    );
    let mut conflicting_selectors = config.clone();
    conflicting_selectors
        .projects
        .get_mut(&project_name)
        .unwrap()
        .pull_requests
        .as_mut()
        .unwrap()
        .handlers[0]
        .catch_all = true;
    assert!(
        artidezi_config::validate(&conflicting_selectors)
            .iter()
            .any(|p| p.0.contains("exactly one of authors, author_regex"))
    );
    for pattern in ["", "(", "x*"] {
        let mut invalid_author = config.clone();
        let handler = &mut invalid_author
            .projects
            .get_mut(&project_name)
            .unwrap()
            .pull_requests
            .as_mut()
            .unwrap()
            .handlers[0];
        handler.authors = None;
        handler.author_regex = Some(pattern.into());
        assert!(
            artidezi_config::validate(&invalid_author)
                .iter()
                .any(|p| p.0.contains("author_regex must be a valid regex")),
            "{pattern:?}"
        );
    }
    for pattern in ["", "("] {
        let mut invalid_title = config.clone();
        invalid_title
            .projects
            .get_mut(&project_name)
            .unwrap()
            .pull_requests
            .as_mut()
            .unwrap()
            .handlers[0]
            .title_regex = Some(pattern.into());
        assert!(
            artidezi_config::validate(&invalid_title)
                .iter()
                .any(|p| p.0.contains("title_regex must be a nonempty valid regex"))
        );
    }
    let mut title_catch_all = config.clone();
    let title_catch_all_handler = &mut title_catch_all
        .projects
        .get_mut(&project_name)
        .unwrap()
        .pull_requests
        .as_mut()
        .unwrap()
        .handlers[0];
    title_catch_all_handler.authors = None;
    title_catch_all_handler.catch_all = true;
    title_catch_all_handler.title_regex = Some("selected-package".into());
    assert!(
        artidezi_config::validate(&title_catch_all)
            .iter()
            .any(|p| p.0.contains("title_regex requires authors or author_regex"))
    );
    let discovery = config
        .projects
        .get_mut(&project_name)
        .unwrap()
        .pull_requests
        .as_mut()
        .unwrap();
    discovery.handlers[0].authors = None;
    discovery.handlers[0].catch_all = true;
    discovery.handlers.push(PullRequestHandler {
        adaptation_action: Default::default(),
        target_conflicts: Default::default(),
        safe_verdict_action: Default::default(),
        safe_verdict_checks: Default::default(),
        mode: Default::default(),
        id: "unreachable".into(),
        ..handler
    });
    assert!(
        artidezi_config::validate(&config)
            .iter()
            .any(|p| p.0.contains("unreachable"))
    );
    config
        .projects
        .get_mut(&project_name)
        .unwrap()
        .pull_requests
        .as_mut()
        .unwrap()
        .handlers
        .pop();
    let duplicate = config.projects[&project_name].clone();
    config.projects.insert("overlapping".into(), duplicate);
    assert!(
        artidezi_config::validate(&config)
            .iter()
            .any(|p| p.0.contains("already watched"))
    );
}

#[test]
fn unknown_field_is_a_parse_error() {
    let text = VALID.replace("data_dir:", "data_dirr:");
    assert!(matches!(parse(&text), Err(LoadError::Parse(_))));
}

#[test]
fn dangling_references_are_reported() {
    let text = VALID.replace(
        "model_endpoint: openai-chatgpt-personal",
        "model_endpoint: nope",
    );
    let problems = problems_of(&text);
    assert!(
        problems
            .iter()
            .any(|p| p.contains("model_endpoint \"nope\" does not exist")),
        "{problems:?}"
    );
}

#[test]
fn harness_and_endpoint_provider_must_match() {
    let text = VALID.replace("    harness: codex\n", "    harness: claude\n");
    let problems = problems_of(&text);
    assert!(
        problems
            .iter()
            .any(|p| p.contains("cannot use a Openai endpoint")),
        "{problems:?}"
    );
}

#[test]
fn claude_profiles_validate_model_settings() {
    let text = VALID.replacen("    harness: codex\n", "    harness: claude\n", 1);
    let problems = problems_of(&text);
    assert!(
        problems
            .iter()
            .any(|p| p.contains("does not understand model_settings.model_reasoning_effort")),
        "{problems:?}"
    );
    let text = text.replace("model_reasoning_effort: xhigh", "effort: extreme");
    let problems = problems_of(&text);
    assert!(
        problems
            .iter()
            .any(|p| p.contains("model_settings.effort must be one of")),
        "{problems:?}"
    );
    let text = text.replace(
        "effort: extreme",
        "effort: medium\n      max_budget_usd: 3\n      max_output_tokens: 8192",
    );
    assert!(
        !problems_of(&text)
            .iter()
            .any(|p| p.contains("model_settings")),
    );
    for invalid in ["0", "-1", "1.5", "'8192'", "4294967296"] {
        let text = text.replace(
            "max_output_tokens: 8192",
            &format!("max_output_tokens: {invalid}"),
        );
        assert!(
            problems_of(&text).iter().any(|p| p
                .contains("model_settings.max_output_tokens must be a positive 32-bit integer")),
            "{invalid}"
        );
    }
}

#[test]
fn network_allowlist_needs_domains() {
    let text = VALID.replace(
        "mode: public_internet\n        denied_domains",
        "mode: domain_allowlist\n        denied_domains",
    );
    let problems = problems_of(&text);
    assert!(
        problems
            .iter()
            .any(|p| p.contains("allowed_domains is mandatory")),
        "{problems:?}"
    );
}

#[test]
fn defaults_must_be_within_allowed_lists() {
    let text = VALID.replace("default_delivery_mode: merge_request\n", "default_delivery_mode: direct_push_fast_forward\n")
        .replace("allowed_delivery_modes: [merge_request, merge_request_with_automerge, direct_push_fast_forward]", "allowed_delivery_modes: [merge_request]");
    let problems = problems_of(&text);
    assert!(
        problems
            .iter()
            .any(|p| p.contains("not in allowed_delivery_modes")),
        "{problems:?}"
    );
}

#[test]
fn resolution_freezes_policy_and_respects_allowlists() {
    let config = parse(VALID).unwrap();
    let outcomes = config.projects["acme-roles"].manual_task_outcomes();
    assert_eq!(
        outcomes,
        vec![Outcome::Proposal, Outcome::NeedsHuman, Outcome::Failed]
    );

    let policy = config
        .resolve_project("acme-roles", &TaskSelection::default(), outcomes.clone())
        .unwrap();
    assert_eq!(policy.delivery_mode, DeliveryMode::MergeRequest);
    assert_eq!(policy.agent_profile.name, "codex-personal");
    assert!(
        policy
            .agent_instructions
            .contains("Inspect only the components relevant to the task")
    );
    assert_eq!(
        policy.agent_profile.model_endpoint.credential_ref,
        "personal-worker-codex"
    );
    assert_eq!(policy.repositories.len(), 2);
    assert_eq!(policy.digest().len(), 64);

    let selection = TaskSelection {
        agent_profile: Some("fake".into()),
        delivery_mode: Some(DeliveryMode::DirectPushFastForward),
    };
    let policy = config
        .resolve_project("acme-roles", &selection, outcomes.clone())
        .unwrap();
    assert_eq!(
        policy.agent_profile.harness,
        artidezi_contract::job::Harness::Fake
    );
    assert_eq!(policy.delivery_mode, DeliveryMode::DirectPushFastForward);

    let selection = TaskSelection {
        agent_profile: Some("ghost".into()),
        delivery_mode: None,
    };
    assert_eq!(
        config
            .resolve_project("acme-roles", &selection, outcomes)
            .unwrap_err(),
        ResolveError::ProfileNotAllowed("ghost".into())
    );
}

#[test]
fn github_requires_explicit_installation_scope_and_explicit_merge_policy() {
    use artidezi_config::model::{ForgeProvider, GithubApp};
    let mut config = parse(VALID).unwrap();
    let forge = config.forges.get_mut("forge-acme").unwrap();
    forge.provider = ForgeProvider::Github;
    forge.api_base_url = "https://api.github.com".into();
    forge.github_app = Some(GithubApp {
        client_id: "Iv.fixture".into(),
        installation_id: 42,
        account: "acme".into(),
    });
    let project = config.projects.values_mut().next().unwrap();
    project.effects.publish_adaptation_merge_requests = false;
    project.effects.merge_source_merge_request_on_safe_verdict = false;
    for repo in project.repositories.values_mut() {
        repo.tagging = None;
    }
    assert!(
        artidezi_config::validate(&config).is_empty(),
        "{:?}",
        artidezi_config::validate(&config)
    );
    assert!(config.manual_tasks_available(config.projects.values().next().unwrap()));
    for variant in 0..5 {
        let mut bad = config.clone();
        match variant {
            0 => bad.forges.get_mut("forge-acme").unwrap().github_app = None,
            1 => {
                bad.forges.get_mut("forge-acme").unwrap().api_base_url = "http://127.0.0.1:1".into()
            }
            2 => {
                bad.forges
                    .get_mut("forge-acme")
                    .unwrap()
                    .github_app
                    .as_mut()
                    .unwrap()
                    .account = "other".into()
            }
            3 => {
                bad.projects
                    .values_mut()
                    .next()
                    .unwrap()
                    .effects
                    .merge_source_merge_request_on_safe_verdict = true
            }
            4 => bad.forges.get_mut("forge-acme").unwrap().credential_ref = "../key".into(),
            _ => unreachable!(),
        }
        assert!(
            !artidezi_config::validate(&bad).is_empty(),
            "variant {variant}"
        );
    }
}

#[test]
fn publication_requires_both_a_handler_opt_in_and_project_effect() {
    use artidezi_config::model::{
        PullRequestAction, PullRequestDiscovery, PullRequestHandler, PullRequestMode,
    };
    let mut config = parse(VALID).unwrap();
    let project = config.projects.values_mut().next().unwrap();
    let repo = project
        .repositories
        .iter()
        .find(|(_, r)| r.agent_access == artidezi_contract::common::RepositoryAccess::ReadWrite)
        .unwrap()
        .0
        .clone();
    project.effects.merge_source_merge_request_on_safe_verdict = false;
    project.pull_requests = Some(PullRequestDiscovery {
        app_sources: Default::default(),
        poll_interval_seconds: 60,
        settle_seconds: 0,
        max_runs_per_pull_request: 3,
        max_active_tasks: 1,
        repositories: vec![repo],
        ci_log_context: Default::default(),
        retries: Default::default(),
        handlers: vec![PullRequestHandler {
            adaptation_action: Default::default(),
            target_conflicts: Default::default(),
            safe_verdict_action: Default::default(),
            safe_verdict_checks: Default::default(),
            id: "updates".into(),
            agent_profile: None,
            authors: Some(vec!["updater".into()]),
            author_regex: None,
            title_regex: None,
            catch_all: false,
            action: PullRequestAction::Assess,
            mode: PullRequestMode::Publish,
            wait_for_checks_to_finish: true,
            require_successful_checks: false,
            ci_context: Default::default(),
            instructions: "Assess compatibility".into(),
        }],
    });
    project.effects.publish_adaptation_merge_requests = true;
    assert!(artidezi_config::validate(&config).is_empty());
    config
        .projects
        .values_mut()
        .next()
        .unwrap()
        .effects
        .publish_adaptation_merge_requests = false;
    assert!(
        artidezi_config::validate(&config)
            .iter()
            .any(|p| p.0.contains("publish mode requires"))
    );
    let p = config.projects.values_mut().next().unwrap();
    p.effects.publish_adaptation_merge_requests = true;
    p.effects.merge_source_merge_request_on_safe_verdict = true;
    assert!(
        artidezi_config::validate(&config)
            .iter()
            .any(|p| p.0.contains("automatic source merging"))
    );
}

/// A valid project whose only handler merges `renovate[bot]` pull requests on a GitHub forge.
fn github_merge_handler_config() -> artidezi_config::Config {
    use artidezi_config::model::*;
    let mut config = parse(VALID).unwrap();
    let forge = config.forges.get_mut("forge-acme").unwrap();
    forge.provider = ForgeProvider::Github;
    forge.api_base_url = "https://api.github.com".into();
    forge.github_app = Some(GithubApp {
        client_id: "Iv.fixture".into(),
        installation_id: 42,
        account: "acme".into(),
    });
    let project = config.projects.values_mut().next().unwrap();
    for repo in project.repositories.values_mut() {
        repo.tagging = None;
    }
    let repo = project
        .repositories
        .iter()
        .find(|(_, r)| r.agent_access == artidezi_contract::common::RepositoryAccess::ReadWrite)
        .unwrap()
        .0
        .clone();
    project.effects.publish_adaptation_merge_requests = true;
    project.effects.merge_source_merge_request_on_safe_verdict = true;
    project.pull_requests = Some(PullRequestDiscovery {
        app_sources: Default::default(),
        poll_interval_seconds: 60,
        settle_seconds: 0,
        max_runs_per_pull_request: 3,
        max_active_tasks: 1,
        repositories: vec![repo],
        ci_log_context: Default::default(),
        retries: Default::default(),
        handlers: vec![PullRequestHandler {
            adaptation_action: Default::default(),
            target_conflicts: Default::default(),
            id: "renovate".into(),
            agent_profile: None,
            authors: Some(vec!["renovate[bot]".into()]),
            author_regex: None,
            title_regex: None,
            catch_all: false,
            mode: PullRequestMode::Publish,
            action: PullRequestAction::Assess,
            safe_verdict_action: SafeVerdictAction::Merge,
            safe_verdict_checks: Default::default(),
            wait_for_checks_to_finish: true,
            require_successful_checks: false,
            ci_context: Default::default(),
            instructions: "Assess".into(),
        }],
    });
    assert!(
        artidezi_config::validate(&config).is_empty(),
        "{:?}",
        artidezi_config::validate(&config)
    );
    config
}

#[test]
fn source_actions_are_opt_in_and_reject_unscoped_and_dry_run_authority() {
    use artidezi_config::model::*;
    let mut config = github_merge_handler_config();
    for variant in 0..5 {
        let mut bad = config.clone();
        let p = bad.projects.values_mut().next().unwrap();
        let h = &mut p.pull_requests.as_mut().unwrap().handlers[0];
        match variant {
            0 => h.authors = None,
            1 => h.mode = PullRequestMode::DryRun,
            2 => h.authors = Some(vec![]),
            3 => p.effects.merge_source_merge_request_on_safe_verdict = false,
            4 => p.effects.publish_adaptation_merge_requests = false,
            _ => unreachable!(),
        }
        assert!(!artidezi_config::validate(&bad).is_empty(), "{variant}");
    }
    let p = config.projects.values_mut().next().unwrap();
    p.effects.merge_source_merge_request_on_safe_verdict = false;
    p.pull_requests.as_mut().unwrap().handlers[0].safe_verdict_action = SafeVerdictAction::Approve;
    assert!(artidezi_config::validate(&config).is_empty());
}

fn handler(
    config: &mut artidezi_config::Config,
) -> &mut artidezi_config::model::PullRequestHandler {
    &mut config
        .projects
        .values_mut()
        .next()
        .unwrap()
        .pull_requests
        .as_mut()
        .unwrap()
        .handlers[0]
}

#[test]
fn acting_without_forge_checks_is_an_explicit_approve_or_merge_opt_in() {
    use artidezi_config::model::*;
    let mut config = github_merge_handler_config();
    // Omitted, it means passing checks and is not written back out.
    assert_eq!(
        handler(&mut config).safe_verdict_checks,
        SafeVerdictChecks::Passing
    );
    assert!(
        !serde_json::to_string(handler(&mut config))
            .unwrap()
            .contains("safe_verdict_checks")
    );

    handler(&mut config).safe_verdict_checks = SafeVerdictChecks::PassingOrNone;
    assert!(
        artidezi_config::validate(&config).is_empty(),
        "{:?}",
        artidezi_config::validate(&config)
    );
    handler(&mut config).safe_verdict_action = SafeVerdictAction::Approve;
    config
        .projects
        .values_mut()
        .next()
        .unwrap()
        .effects
        .merge_source_merge_request_on_safe_verdict = false;
    assert!(artidezi_config::validate(&config).is_empty());

    // Nothing to relax for a comment-only handler.
    let mut bad = config.clone();
    handler(&mut bad).safe_verdict_action = SafeVerdictAction::Comment;
    let problems = artidezi_config::validate(&bad);
    assert!(
        problems.iter().any(|p| p
            .to_string()
            .contains("only applies to safe_verdict_action approve or merge")),
        "{problems:?}"
    );
    // Without checks, that freshness gate would refuse every comment review and adaptation.
    let mut bad = config.clone();
    handler(&mut bad).require_successful_checks = true;
    let problems = artidezi_config::validate(&bad);
    assert!(
        problems.iter().any(|p| p
            .to_string()
            .contains("requires require_successful_checks: false")),
        "{problems:?}"
    );

    let yaml = include_str!("fixtures/valid.yaml");
    assert!(
        artidezi_config::parse(&format!(
            "{yaml}    pull_requests:\n      poll_interval_seconds: 60\n      settle_seconds: 0\n      max_runs_per_pull_request: 1\n      max_active_tasks: 1\n      repositories: [x]\n      handlers:\n        - id: h\n          authors: [a]\n          action: assess\n          require_successful_checks: false\n          safe_verdict_checks: skipped\n          instructions: x\n"
        ))
        .is_err(),
        "unknown values are rejected"
    );
}

#[test]
fn a_merge_handler_may_merge_any_author_it_names() {
    // Whether an author is a bot or a trusted person is the operator's decision, not a login shape.
    let mut config = github_merge_handler_config();
    for author in ["deps-bot", "a-human", "acme-updates[bot]"] {
        config
            .projects
            .values_mut()
            .next()
            .unwrap()
            .pull_requests
            .as_mut()
            .unwrap()
            .handlers[0]
            .authors = Some(vec![author.into()]);
        assert!(
            artidezi_config::validate(&config).is_empty(),
            "{author}: {:?}",
            artidezi_config::validate(&config)
        );
    }
}

#[test]
fn a_merge_handler_may_name_its_authors_by_pattern_or_take_every_author() {
    let mut config = github_merge_handler_config();
    let handler = &mut config
        .projects
        .values_mut()
        .next()
        .unwrap()
        .pull_requests
        .as_mut()
        .unwrap()
        .handlers[0];
    handler.authors = None;
    handler.author_regex = Some(r"[a-z-]+\[bot\]".into());
    handler.title_regex = Some("^Update ".into());
    assert!(
        artidezi_config::validate(&config).is_empty(),
        "{:?}",
        artidezi_config::validate(&config)
    );
    let handler = &config
        .projects
        .values()
        .next()
        .unwrap()
        .pull_requests
        .as_ref()
        .unwrap()
        .handlers[0];
    // The pattern covers the whole login, ignoring case, like an exact author.
    assert!(handler.matches_pull_request("Renovate[bot]", "Update x"));
    assert!(!handler.matches_pull_request("renovate[bot]-impostor", "Update x"));
    assert!(!handler.matches_pull_request("not renovate[bot]", "Update x"));
    assert!(!handler.matches_pull_request("renovate[bot]", "Bump x"));
    let handler = &mut config
        .projects
        .values_mut()
        .next()
        .unwrap()
        .pull_requests
        .as_mut()
        .unwrap()
        .handlers[0];
    handler.author_regex = None;
    handler.title_regex = None;
    handler.catch_all = true;
    assert!(
        artidezi_config::validate(&config).is_empty(),
        "{:?}",
        artidezi_config::validate(&config)
    );
}

#[test]
fn adaptation_merging_is_a_separate_explicit_opt_in() {
    use artidezi_config::model::*;
    let mut config = github_merge_handler_config();
    {
        let p = config.projects.values_mut().next().unwrap();
        p.effects.merge_adaptation_merge_requests = true;
        p.pull_requests.as_mut().unwrap().handlers[0].adaptation_action = AdaptationAction::Merge;
    }
    assert!(
        artidezi_config::validate(&config).is_empty(),
        "{:?}",
        artidezi_config::validate(&config)
    );
    for variant in 0..5 {
        let mut bad = config.clone();
        let p = bad.projects.values_mut().next().unwrap();
        let h = &mut p.pull_requests.as_mut().unwrap().handlers[0];
        match variant {
            0 => p.effects.merge_adaptation_merge_requests = false,
            1 => h.adaptation_action = AdaptationAction::Review,
            2 => p.draft_merge_requests = true,
            3 => {
                h.mode = PullRequestMode::DryRun;
                h.safe_verdict_action = SafeVerdictAction::Comment;
                p.effects.merge_source_merge_request_on_safe_verdict = false;
            }
            4 => {
                // Every writable repository could receive an adaptation.
                bad.forges.get_mut("forge-acme").unwrap().provider = ForgeProvider::Fake;
            }
            _ => unreachable!(),
        }
        assert!(
            artidezi_config::validate(&bad)
                .iter()
                .any(|p| p.0.contains("adaptation")),
            "{variant}: {:?}",
            artidezi_config::validate(&bad)
        );
    }
    // Stored policies and configurations without the effect still load.
    let effects: Effects = serde_json::from_str(
        r#"{"merge_source_merge_request_on_safe_verdict": false, "publish_adaptation_merge_requests": true}"#,
    )
    .unwrap();
    assert!(!effects.merge_adaptation_merge_requests);
    assert!(
        !serde_json::to_string(&effects)
            .unwrap()
            .contains("merge_adaptation")
    );
}

#[test]
fn forgejo_sources_may_be_approved_or_merged() {
    use artidezi_config::model::{ForgeProvider, SafeVerdictAction};
    let mut config = github_merge_handler_config();
    let forge = config.forges.get_mut("forge-acme").unwrap();
    forge.provider = ForgeProvider::Forgejo;
    forge.api_base_url = "https://code.example.org".into();
    forge.github_app = None;
    let handler = &mut config
        .projects
        .values_mut()
        .next()
        .unwrap()
        .pull_requests
        .as_mut()
        .unwrap()
        .handlers[0];
    handler.authors = Some(vec!["renovate-bot".into()]);
    assert!(
        artidezi_config::validate(&config).is_empty(),
        "{:?}",
        artidezi_config::validate(&config)
    );
    let p = config.projects.values_mut().next().unwrap();
    p.effects.merge_source_merge_request_on_safe_verdict = false;
    p.pull_requests.as_mut().unwrap().handlers[0].safe_verdict_action = SafeVerdictAction::Approve;
    assert!(artidezi_config::validate(&config).is_empty());
    // The fake forge has no source actions.
    config.forges.get_mut("forge-acme").unwrap().provider = ForgeProvider::Fake;
    assert!(
        artidezi_config::validate(&config)
            .iter()
            .any(|p| p.0.contains("GitHub or Forgejo"))
    );
}

#[test]
fn the_former_merge_effect_name_is_still_accepted() {
    let config = parse(&VALID.replace(
        "merge_source_merge_request_on_safe_verdict",
        "merge_renovate_merge_request_on_safe_verdict",
    ))
    .unwrap();
    assert_eq!(config, parse(VALID).unwrap());
    let effects: artidezi_config::model::Effects = serde_json::from_str(
        r#"{"merge_renovate_merge_request_on_safe_verdict": true, "publish_adaptation_merge_requests": true}"#,
    )
    .unwrap();
    assert!(effects.merge_source_merge_request_on_safe_verdict);
}

#[test]
fn shipped_examples_are_valid() {
    for example in [
        include_str!("../../../etc/example.yaml"),
        include_str!("../../../etc/github-dry-run.yaml"),
    ] {
        artidezi_config::parse(example).expect("example should be valid");
    }
}

#[test]
fn attention_grace_has_defaults_project_overrides_and_bounds() {
    use artidezi_config::model::{ProjectAttention, ProjectAttentionGrace};
    let mut config = parse(VALID).unwrap();
    let project = config.projects.keys().next().unwrap().clone();
    let instance = config.attention_grace(None);
    assert_eq!(
        (
            instance.decision_seconds,
            instance.stuck_seconds,
            instance.system_seconds
        ),
        (900, 86_400, 1_800)
    );
    assert_eq!(config.attention_grace(Some(&project)), instance);

    config.projects.get_mut(&project).unwrap().attention = Some(ProjectAttention {
        grace: ProjectAttentionGrace {
            stuck_seconds: Some(3_600),
            people_seconds: Some(60),
            ..Default::default()
        },
        ..Default::default()
    });
    let own = config.attention_grace(Some(&project));
    assert_eq!(
        (own.decision_seconds, own.stuck_seconds, own.people_seconds),
        (900, 3_600, 60)
    );
    assert_eq!(config.attention_grace(Some("unknown")), instance);
    assert!(artidezi_config::validate(&config).is_empty());

    config.projects.get_mut(&project).unwrap().attention = Some(ProjectAttention {
        grace: ProjectAttentionGrace {
            decision_seconds: Some(91 * 86_400),
            ..Default::default()
        },
        ..Default::default()
    });
    config.instance.attention.grace.system_seconds = 91 * 86_400;
    let problems: Vec<_> = artidezi_config::validate(&config)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert!(
        problems
            .iter()
            .any(|p| p.starts_with("instance.attention.grace"))
    );
    assert!(
        problems
            .iter()
            .any(|p| p.contains(&format!("project {project}: attention.grace")))
    );

    let yaml = VALID.replacen(
        "instance:\n",
        "instance:\n  attention:\n    grace:\n      stuck_seconds: 7200\n",
        1,
    );
    assert_eq!(
        parse(&yaml).unwrap().attention_grace(None).stuck_seconds,
        7_200
    );
    let unknown = VALID.replacen(
        "instance:\n",
        "instance:\n  attention:\n    grace:\n      later_seconds: 1\n",
        1,
    );
    assert!(parse(&unknown).is_err());
}

#[test]
fn observation_has_defaults_project_switches_and_bounds() {
    use artidezi_config::model::{ProjectAttention, ProjectObservation};
    let mut config = parse(VALID).unwrap();
    let project = config.projects.keys().next().unwrap().clone();
    let observation = config.instance.attention.observation;
    assert_eq!(
        (
            observation.interval_seconds,
            observation.full_reconciliation_seconds,
            observation.unanswered_days,
            observation.renovate_interval_seconds,
            observation.renovate_stale_days
        ),
        (600, 86_400, 3, 21_600, 30)
    );
    assert_eq!(config.attention_grace(None).people_seconds, 3_600);
    // Every signal is observed unless a project turns it off.
    assert_eq!(
        config.observation_of(&project),
        ProjectObservation::default()
    );
    assert!(config.observation_of(&project).people && config.observation_of(&project).renovate);
    assert_eq!(config.unanswered_days(&project), 3);

    config.projects.get_mut(&project).unwrap().attention = Some(ProjectAttention {
        observe: ProjectObservation {
            people: false,
            renovate: true,
        },
        unanswered_days: Some(10),
        ..Default::default()
    });
    assert!(!config.observation_of(&project).people);
    assert_eq!(config.unanswered_days(&project), 10);
    assert!(artidezi_config::validate(&config).is_empty());

    config.projects.get_mut(&project).unwrap().attention = Some(ProjectAttention {
        unanswered_days: Some(0),
        ..Default::default()
    });
    config.instance.attention.observation.interval_seconds = 10;
    let forge = config.forges.values_mut().next().unwrap();
    forge.automation_logins = vec!["renovate bot".into()];
    let problems: Vec<_> = artidezi_config::validate(&config)
        .iter()
        .map(ToString::to_string)
        .collect();
    for expected in [
        "attention.unanswered_days must be between 1 and 365",
        "instance.attention.observation intervals must be between 60 seconds and 90 days",
        "automation_logins must be logins without spaces",
    ] {
        assert!(
            problems.iter().any(|p| p.contains(expected)),
            "{expected}: {problems:?}"
        );
    }

    let yaml = VALID.replacen(
        "instance:\n",
        "instance:\n  attention:\n    observation:\n      unanswered_days: 7\n",
        1,
    );
    assert_eq!(
        parse(&yaml)
            .unwrap()
            .instance
            .attention
            .observation
            .unanswered_days,
        7
    );
}

#[test]
fn forges_know_their_web_root_and_automation_accounts() {
    let mut config = parse(VALID).unwrap();
    let forge = config.forges.values_mut().next().unwrap();
    forge.automation_logins = vec!["Renovate".into()];
    assert!(forge.automation_login("renovate"));
    assert!(forge.automation_login(&forge.bot_login.to_uppercase()));
    assert!(!forge.automation_login("ann"));
    forge.web_base_url = Some("https://code.example.org/".into());
    assert_eq!(forge.web_root(), "https://code.example.org");
}

#[test]
fn forges_link_issues_and_pull_requests_by_their_own_web_paths() {
    let mut config = parse(VALID).unwrap();
    let forge = config.forges.values_mut().next().unwrap();
    forge.web_base_url = Some("https://code.example.org/".into());
    forge.provider = ForgeProvider::Forgejo;
    assert_eq!(
        forge.thread_web_url("org/app", 7, true),
        "https://code.example.org/org/app/pulls/7"
    );
    assert_eq!(
        forge.thread_web_url("org/app", 8, false),
        "https://code.example.org/org/app/issues/8"
    );
    forge.provider = ForgeProvider::Github;
    forge.web_base_url = None;
    assert_eq!(
        forge.thread_web_url("org/app", 7, true),
        "https://github.com/org/app/pull/7"
    );
    assert_eq!(
        forge.thread_web_url("org/app", 8, false),
        "https://github.com/org/app/issues/8"
    );
}

#[test]
fn forges_link_files_at_a_commit() {
    let mut config = parse(VALID).unwrap();
    let forge = config.forges.values_mut().next().unwrap();
    forge.web_base_url = Some("https://code.example.org/".into());
    forge.provider = ForgeProvider::Forgejo;
    assert_eq!(
        forge.file_web_url("org/app", "abc123", "config/settings.php", Some(57)),
        "https://code.example.org/org/app/src/commit/abc123/config/settings.php#L57"
    );
    forge.provider = ForgeProvider::Github;
    forge.web_base_url = None;
    assert_eq!(
        forge.file_web_url("org/app", "abc123", "docs/A file (old).md", None),
        "https://github.com/org/app/blob/abc123/docs/A%20file%20%28old%29.md"
    );
}

#[test]
fn email_notifications_need_a_base_url_valid_addresses_and_safe_credentials() {
    let hash = "$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let text = format!(
        "{VALID}\nui_access:\n  schema_version: 1\n  accounts:\n    alice:\n      display_name: Alice\n      initial_password_hash: '{hash}'\n      instance_admin: true\n      email: alice@example.com\n"
    )
    .replace(
        "  admin_token_ref: admin-token\n",
        "  admin_token_ref: admin-token\n  web_base_url: https://artidezi.example.com\n  notifications:\n    email:\n      from_address: artidezi@example.com\n      smtp: {host: smtp.example.com, port: 587, tls: starttls, username: artidezi, password_ref: smtp-password}\n",
    );
    let config = parse(&text).unwrap();
    let email = config.instance.notifications.unwrap().email.unwrap();
    assert_eq!(email.max_items_per_message, 50);
    assert_eq!(email.smtp.timeout_seconds, 30);

    let fails = |from: &str, to: &str, needle: &str| {
        let problems = problems_of(&text.replace(from, to));
        assert!(
            problems.iter().any(|p| p.contains(needle)),
            "{to:?}: {problems:?}"
        );
    };
    fails(
        "  web_base_url: https://artidezi.example.com\n",
        "",
        "requires instance.web_base_url",
    );
    fails(
        "https://artidezi.example.com",
        "https://artidezi.example.com/?next=x",
        "instance.web_base_url",
    );
    fails(
        "alice@example.com",
        "Alice <alice@example.com>",
        "invalid email",
    );
    fails(
        "alice@example.com",
        "\"alice@example.com\\r\\nBcc: x@y.z\"",
        "invalid email",
    );
    fails("artidezi@example.com", "artidezi", "from_address");
    fails("tls: starttls", "tls: none", "credentials need tls");
    fails(", password_ref: smtp-password", "", "go together");
    assert!(
        problems_of(
            &text
                .replace("tls: starttls", "tls: none")
                .replace("smtp.example.com", "localhost")
        )
        .is_empty()
    );
}

#[test]
fn ntfy_notifications_need_https_credentials_and_a_topic_per_person() {
    let hash = "$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let text = format!(
        "{VALID}\nui_access:\n  schema_version: 1\n  accounts:\n    alice:\n      display_name: Alice\n      initial_password_hash: '{hash}'\n      instance_admin: true\n      ntfy_topic: artidezi-alice\n    bob:\n      display_name: Bob\n      initial_password_hash: '{hash}'\n      ntfy_topic: artidezi-bob\n"
    )
    .replace(
        "  admin_token_ref: admin-token\n",
        "  admin_token_ref: admin-token\n  web_base_url: https://artidezi.example.com\n  notifications:\n    ntfy:\n      base_url: https://ntfy.example.com\n      token_ref: ntfy-token\n",
    );
    let config = parse(&text).unwrap();
    let ntfy = config
        .instance
        .notifications
        .as_ref()
        .unwrap()
        .ntfy
        .clone()
        .unwrap();
    assert_eq!(ntfy.max_items_per_message, 10);
    assert_eq!(ntfy.timeout_seconds, 30);
    assert_eq!(ntfy.token_ref.as_deref(), Some("ntfy-token"));
    let accounts = &config.ui_access.as_ref().unwrap().accounts;
    assert_eq!(accounts["bob"].ntfy_topic.as_deref(), Some("artidezi-bob"));
    // Topic names are disclosure: debug output does not show them.
    assert!(!format!("{:?}", accounts["bob"]).contains("artidezi-bob"));

    let fails = |from: &str, to: &str, needle: &str| {
        let problems = problems_of(&text.replace(from, to));
        assert!(
            problems.iter().any(|p| p.contains(needle)),
            "{to:?}: {problems:?}"
        );
    };
    fails(
        "  web_base_url: https://artidezi.example.com\n",
        "",
        "ntfy requires instance.web_base_url",
    );
    fails(
        "https://ntfy.example.com",
        "http://ntfy.example.com",
        "must use https",
    );
    fails(
        "https://ntfy.example.com",
        "https://user:pw@ntfy.example.com",
        "ntfy.base_url",
    );
    fails("ntfy-token\n", "../token\n", "token_ref must be a plain");
    fails("      token_ref: ntfy-token\n", "", "needs credentials");
    fails(
        "      token_ref: ntfy-token\n",
        "      token_ref: ntfy-token\n      username: artidezi\n      password_ref: ntfy-password\n",
        "not both",
    );
    fails(
        "      token_ref: ntfy-token\n",
        "      username: artidezi\n",
        "go together",
    );
    fails(
        "      token_ref: ntfy-token\n",
        "      token_ref: ntfy-token\n      max_items_per_message: 51\n",
        "max_items_per_message",
    );
    fails("artidezi-bob", "bob/../alice", "invalid ntfy_topic");
    // ntfy reserves the names of its own pages and API.
    fails("artidezi-bob", "docs", "a name ntfy reserves");
    fails("artidezi-bob", "v1", "a name ntfy reserves");
    fails(
        "      token_ref: ntfy-token\n",
        "      token_ref: ntfy-token\n      timeout_seconds: 121\n",
        "timeout_seconds must be between 1 and 120",
    );
    fails("artidezi-bob", "artidezi-alice", "share an ntfy_topic");
    // Basic authentication, and plain HTTP to a server on the same host.
    assert!(
        problems_of(&text.replace(
            "      base_url: https://ntfy.example.com\n      token_ref: ntfy-token\n",
            "      base_url: http://127.0.0.1:8090\n      username: artidezi\n      password_ref: ntfy-password\n",
        ))
        .is_empty()
    );
    assert!(
        problems_of(&text.replace("https://ntfy.example.com", "http://localhost:2586")).is_empty()
    );
}

#[test]
fn improvements_have_defaults_and_validate_repositories_and_handlers() {
    use artidezi_config::model::{
        Improvements, PullRequestAction, PullRequestDiscovery, PullRequestHandler,
    };
    use artidezi_contract::improvements::ImprovementLevel;

    let block: Improvements = serde_saphyr::from_str(
        "level: important\nmax_open_fix_prs: 3\nreport_repositories: [acme-playbook]\n",
    )
    .unwrap();
    assert_eq!(block.level, ImprovementLevel::Important);
    assert_eq!(block.max_issues_per_review, 20);
    assert_eq!(block.label, "artidezi-improvement");
    assert!(serde_saphyr::from_str::<Improvements>("max_open_fix_prs: 3\n").is_err());
    assert!(serde_saphyr::from_str::<Improvements>("level: important\n").is_err());

    let mut config = parse(VALID).unwrap();
    let name = config.projects.keys().next().unwrap().clone();
    let handler = |action| PullRequestHandler {
        adaptation_action: Default::default(),
        target_conflicts: Default::default(),
        safe_verdict_action: Default::default(),
        safe_verdict_checks: Default::default(),
        mode: Default::default(),
        id: "renovate".into(),
        agent_profile: None,
        authors: Some(vec!["renovate[bot]".into()]),
        author_regex: None,
        title_regex: None,
        catch_all: false,
        action,
        wait_for_checks_to_finish: true,
        require_successful_checks: false,
        ci_context: Default::default(),
        instructions: "Assess".into(),
    };
    let project = config.projects.get_mut(&name).unwrap();
    project.improvements = Some(block.clone());
    let problems = artidezi_config::validate(&config);
    assert!(
        problems
            .iter()
            .any(|p| p.0.contains("improvements require a pull request handler")),
        "{problems:?}"
    );

    let project = config.projects.get_mut(&name).unwrap();
    project.pull_requests = Some(PullRequestDiscovery {
        app_sources: Default::default(),
        poll_interval_seconds: 60,
        settle_seconds: 10,
        max_runs_per_pull_request: 3,
        max_active_tasks: 1,
        repositories: vec!["ansible-role-notes".into()],
        ci_log_context: Default::default(),
        retries: Default::default(),
        handlers: vec![handler(PullRequestAction::Assess)],
    });
    assert!(artidezi_config::validate(&config).is_empty());

    for (change, needle) in [
        (
            Improvements {
                report_repositories: vec!["ansible-role-notes".into()],
                ..block.clone()
            },
            "must be a read_only repository",
        ),
        (
            Improvements {
                report_repositories: vec!["missing".into()],
                ..block.clone()
            },
            "must be a read_only repository",
        ),
        (
            Improvements {
                max_open_fix_prs: 21,
                ..block.clone()
            },
            "max_open_fix_prs",
        ),
        (
            Improvements {
                max_open_fix_prs: 0,
                ..block.clone()
            },
            "max_open_fix_prs",
        ),
        (
            Improvements {
                max_issues_per_review: 51,
                ..block.clone()
            },
            "max_issues_per_review",
        ),
        (
            Improvements {
                label: " ".into(),
                ..block.clone()
            },
            "improvements.label",
        ),
        (
            Improvements {
                label: "debt,cleanup".into(),
                ..block.clone()
            },
            "without commas",
        ),
    ] {
        let mut changed = config.clone();
        changed.projects.get_mut(&name).unwrap().improvements = Some(change);
        let problems = artidezi_config::validate(&changed);
        assert!(problems.iter().any(|p| p.0.contains(needle)), "{needle}");
    }

    let mut ignoring = config.clone();
    ignoring
        .projects
        .get_mut(&name)
        .unwrap()
        .pull_requests
        .as_mut()
        .unwrap()
        .handlers = vec![handler(PullRequestAction::Ignore)];
    assert!(
        artidezi_config::validate(&ignoring)
            .iter()
            .any(|p| p.0.contains("improvements require"))
    );

    // Fix PRs need publish_adaptation_merge_requests. A publishing handler is rejected without
    // it, so no project opens issues whose fixes could never start.
    let mut publishing = config.clone();
    let project = publishing.projects.get_mut(&name).unwrap();
    project.pull_requests.as_mut().unwrap().handlers[0].mode =
        artidezi_config::model::PullRequestMode::Publish;
    project.effects.publish_adaptation_merge_requests = false;
    assert!(
        artidezi_config::validate(&publishing).iter().any(|p| p
            .0
            .contains("publish mode requires assess and publish_adaptation_merge_requests")),
        "{:?}",
        artidezi_config::validate(&publishing)
    );
    let project = publishing.projects.get_mut(&name).unwrap();
    project.effects.publish_adaptation_merge_requests = true;
    assert!(
        artidezi_config::validate(&publishing).is_empty(),
        "{:?}",
        artidezi_config::validate(&publishing)
    );

    // Manual tasks never carry the block; discovery freezes it for assessments.
    let policy = config
        .resolve_project(&name, &TaskSelection::default(), vec![Outcome::Proposal])
        .unwrap();
    assert!(policy.improvements.is_none());
    let schema = serde_json::to_string(&schemars::schema_for!(artidezi_config::Config)).unwrap();
    assert!(schema.contains("max_open_fix_prs"));
}

#[test]
fn app_sources_are_checked_like_repositories() {
    let parse = |app: &str| {
        let yaml = include_str!("fixtures/valid.yaml");
        artidezi_config::parse(&format!(
            "{yaml}    pull_requests:\n      poll_interval_seconds: 60\n      settle_seconds: 0\n      max_runs_per_pull_request: 1\n      max_active_tasks: 1\n      repositories: [ansible-role-notes]\n      app_sources: {{{app}}}\n      handlers:\n        - {{id: bots, authors: [bot], action: assess, require_successful_checks: false, instructions: Assess.}}\n"
        ))
    };
    let shop = "shop: {title_regex: '/shop ', forge: forge-acme, remote: acme/shop, branch: main}";
    let config = parse(shop).unwrap();
    let discovery = config
        .projects
        .values()
        .find_map(|p| p.pull_requests.as_ref())
        .unwrap();
    assert_eq!(
        discovery
            .app_sources_for("Update registry.example.org/shop to v2")
            .count(),
        1
    );
    assert_eq!(discovery.app_sources_for("Update shops").count(), 0);
    for (from, to, problem) in [
        ("shop:", "ansible-role-notes:", "must be plain"),
        ("'/shop '", "'('", "title_regex"),
        ("'/shop '", "''", "title_regex"),
        ("forge-acme", "missing", "does not exist"),
        ("acme/shop", "Acme/ansible-role-notes", "appears twice"),
        ("branch: main", "branch: ''", "mandatory"),
    ] {
        let error = format!("{:?}", parse(&shop.replace(from, to)).unwrap_err());
        assert!(error.contains(problem), "{to}: {error}");
    }
}
