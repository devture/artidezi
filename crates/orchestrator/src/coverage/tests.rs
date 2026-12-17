// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
// SPDX-License-Identifier: Apache-2.0

use artidezi_contract::time::SignedDuration;
use artidezi_store::model::{Hold, HoldReason, RenovateHealth};

use super::*;

const CONFIG: &str = r#"
schema_version: 1
instance:
  name: coverage-test
  bot_identity: {name: ArtiDezi, email: bot@artidezi.invalid}
  data_dir: /overridden
  admin_token_ref: admin-token
model_endpoints:
  fake: {provider: none, auth_mode: none, credential_ref: none}
worker_pools:
  personal: {harness_sandbox: disabled, harnesses: [fake], workers: {w1: {token_ref: worker-token}}}
agent_profiles:
  fake: {harness: fake, harness_version_constraint: "*", model: none, model_endpoint: fake, worker_pool: personal}
forges:
  fake: {provider: fake, api_base_url: http://fake.invalid, credential_ref: none, bot_login: "artidezi[bot]"}
projects:
  app:
    description: An application.
    default_agent_profile: fake
    allowed_agent_profiles: [fake]
    default_delivery_mode: merge_request
    allowed_delivery_modes: [merge_request]
    draft_merge_requests: false
    network:
      command_egress: {mode: blocked, denied_domains: [], private_network: blocked, allowed_private_endpoints: []}
      web_search: {mode: disabled, domain_scope: public_internet}
    limits: {wall_clock_seconds: 60, result_json_max_bytes: 65536, max_commits_per_repository: 5, max_diff_bytes_per_repository: 65536, max_commit_message_bytes: 1024}
    effects: {merge_source_merge_request_on_safe_verdict: false, publish_adaptation_merge_requests: true}
    repositories:
      web: {forge: fake, remote: org/Web, branch: main, description: The web app., agent_access: read_write}
      docs: {forge: fake, remote: org/docs, branch: main, description: Documentation., agent_access: read_only}
    pull_requests:
      poll_interval_seconds: 60
      settle_seconds: 0
      max_runs_per_pull_request: 2
      max_active_tasks: 1
      repositories: [web]
      handlers:
        - id: renovate
          authors: [renovate]
          action: assess
          mode: publish
          require_successful_checks: false
          instructions: Assess the update.
"#;

fn now() -> Timestamp {
    "2026-03-10T12:00:00Z".parse().unwrap()
}

fn ago(seconds: i64) -> Timestamp {
    now() - SignedDuration::from_secs(seconds)
}

const WEB: &str = "fake/org/web";

/// The application project and a second one, `lib`, that is a copy watching `org/lib`.
fn config() -> Config {
    let mut config = artidezi_config::parse(CONFIG).unwrap();
    let mut lib = config.projects["app"].clone();
    let mut repository = lib.repositories["web"].clone();
    repository.remote = "org/lib".into();
    lib.repositories = BTreeMap::from([("core".to_owned(), repository)]);
    lib.pull_requests.as_mut().unwrap().repositories = vec!["core".into()];
    config.projects.insert("lib".into(), lib);
    config
}

fn observed(key: &str) -> ObservedRepository {
    ObservedRepository {
        key: key.into(),
        forge: "fake".into(),
        remote: key.trim_start_matches("fake/").into(),
        enrolled_at: Some(ago(10 * 86_400)),
        next_at: now(),
        threads_watermark: None,
        threads_listed_at: None,
        comments_watermark: None,
        last_full_at: None,
        renovate_checked_at: None,
        renovate: RenovateHealth {
            dashboard: Some(12),
            ..RenovateHealth::default()
        },
        unlisted_comments: BTreeMap::new(),
        people_enrolled_at: Some(ago(10 * 86_400)),
    }
}

fn signal(key: &str, name: &str, status: SignalStatus, read: i64) -> ObservationSignal {
    ObservationSignal {
        repository: key.into(),
        signal: name.into(),
        status,
        enrolled_at: ago(10 * 86_400),
        last_attempt_at: ago(60),
        last_success_at: Some(ago(read)),
        detail: None,
    }
}

/// Every signal of a repository, current and read a minute ago.
fn fresh(key: &str) -> Vec<ObservationSignal> {
    [
        SIGNAL_THREADS,
        SIGNAL_COMMENTS,
        SIGNAL_REVIEWS,
        SIGNAL_TARGETS,
        SIGNAL_RENOVATE,
    ]
    .into_iter()
    .map(|name| signal(key, name, SignalStatus::Current, 60))
    .collect()
}

fn subscription(id: &str, scope: SubscriptionScope, projects: &[&str]) -> AttentionSubscription {
    AttentionSubscription {
        id: id.into(),
        user_id: "ann".into(),
        name: format!("Digest {id}"),
        destination: DigestDestination::Email,
        cadence: DigestCadence::Daily,
        time: "09:00".into(),
        weekday: None,
        scope,
        projects: projects.iter().map(|p| (*p).to_owned()).collect(),
        kinds: vec![
            AttentionKind::Decision,
            AttentionKind::People,
            AttentionKind::Stuck,
        ],
        reminder_days: None,
        only_new: false,
        enabled: true,
        version: 1,
        created_at: ago(86_400),
        updated_at: ago(86_400),
        next_run_at: None,
        next_run_timezone: None,
        last_sent_at: None,
        last_error: None,
        last_error_at: None,
    }
}

fn batch(subscription: &str, state: DigestState, attempts: u32) -> DigestBatch {
    DigestBatch {
        id: format!("batch-{subscription}"),
        subscription_id: subscription.into(),
        user_id: "ann".into(),
        subscription_version: 1,
        destination: "ann@example.com".into(),
        due_at: ago(3_600),
        state,
        attempts,
        next_attempt_at: None,
        note: None,
        items: 1,
        new_items: 1,
        reminder: false,
        created_at: ago(3_600),
        finished_at: None,
    }
}

/// State a test changes before computing the preview.
struct World {
    config: Config,
    projects: Vec<String>,
    repositories: Vec<ObservedRepository>,
    signals: Vec<ObservationSignal>,
    overflowing: BTreeMap<String, u64>,
    subscriptions: Vec<AttentionSubscription>,
    digests: Vec<DigestBatch>,
    destinations: DestinationStatus,
    dry_runs: Vec<TrackedPullRequest>,
    paused: bool,
}

impl World {
    /// The application's web repository fully observed and fresh, one working daily digest.
    fn safe() -> Self {
        Self {
            config: config(),
            projects: vec!["app".into()],
            repositories: vec![observed(WEB)],
            signals: fresh(WEB),
            overflowing: BTreeMap::new(),
            subscriptions: vec![subscription("daily", SubscriptionScope::All, &[])],
            digests: vec![batch("daily", DigestState::Sent, 1)],
            destinations: DestinationStatus::default(),
            dry_runs: vec![],
            paused: false,
        }
    }

    fn rows(&self) -> Vec<RepositoryCoverage> {
        preview(&CoverageInput {
            config: &self.config,
            projects: &self.projects,
            repositories: &self.repositories,
            signals: &self.signals,
            overflowing: &self.overflowing,
            subscriptions: &self.subscriptions,
            digests: &self.digests,
            destinations: self.destinations,
            dry_runs: &self.dry_runs,
            discovery_paused: self.paused,
            now: now(),
        })
    }

    fn row(&self, project: &str, repository: &str) -> RepositoryCoverage {
        self.rows()
            .into_iter()
            .find(|row| row.project == project && row.repository_id == repository)
            .unwrap()
    }

    fn web(&self) -> RepositoryCoverage {
        self.row("app", "web")
    }

    fn set_signal(&mut self, name: &str, change: impl FnOnce(&mut ObservationSignal)) {
        let found = self
            .signals
            .iter_mut()
            .find(|signal| signal.repository == WEB && signal.signal == name)
            .unwrap();
        change(found);
    }

    fn app_discovery(&mut self) -> &mut artidezi_config::model::PullRequestDiscovery {
        self.config
            .projects
            .get_mut("app")
            .unwrap()
            .pull_requests
            .as_mut()
            .unwrap()
    }

    fn observe_app(&mut self, observe: serde_json::Value) {
        self.config.projects.get_mut("app").unwrap().attention =
            Some(serde_json::from_value(serde_json::json!({ "observe": observe })).unwrap());
    }
}

fn texts(row: &RepositoryCoverage) -> Vec<&str> {
    row.reasons
        .iter()
        .map(|reason| reason.text.as_str())
        .collect()
}

#[test]
fn a_fully_observed_and_delivered_repository_is_safe_to_unwatch() {
    let row = World::safe().web();
    assert_eq!(
        (row.verdict, row.headline.as_str()),
        (Verdict::Safe, "Safe to unwatch")
    );
    assert!(row.reasons.is_empty());
    assert_eq!(
        (
            row.assessment.state,
            row.people.state,
            row.renovate.state,
            row.renovate.detail.as_deref()
        ),
        (
            CheckState::Covered,
            CheckState::Covered,
            CheckState::Covered,
            Some("Dashboard #12")
        )
    );
    assert_eq!(row.people.detail.as_deref(), Some("Read 1 minute ago"));
    assert_eq!(row.digests.len(), 1);
    assert_eq!(row.digests[0].health, DigestHealth::Working);
    assert_eq!(
        row.digests[0].kinds,
        [
            AttentionKind::Decision,
            AttentionKind::People,
            AttentionKind::Stuck
        ]
    );
    assert!(row.missing.is_empty());
    // The configured remote keeps its case; the stored key is lowercased.
    assert_eq!(row.remote, "org/Web");
}

#[test]
fn repositories_outside_discovery_are_not_observed() {
    let row = World::safe().row("app", "docs");
    assert_eq!(
        (row.verdict, row.headline.as_str()),
        (Verdict::NotObserved, "Keep watching: not observed")
    );
    assert_eq!(row.reasons[0].fix, Fix::Project);
    for check in [&row.assessment, &row.people, &row.renovate] {
        assert_eq!(
            (check.state, check.label.as_str()),
            (CheckState::Gap, "Not observed")
        );
    }
    // One reason for the whole repository, not one per column.
    assert_eq!(row.reasons.len(), 1, "{:?}", texts(&row));
    // A project without discovery lists its repositories the same way.
    let mut world = World::safe();
    world.config.projects.get_mut("app").unwrap().pull_requests = None;
    assert_eq!(world.web().verdict, Verdict::NotObserved);
}

#[test]
fn dry_run_assessments_and_a_paused_instance_keep_watching() {
    let mut world = World::safe();
    world.app_discovery().handlers[0].mode = PullRequestMode::DryRun;
    let row = world.web();
    assert_eq!(
        (
            row.verdict,
            row.headline.as_str(),
            row.assessment.label.as_str()
        ),
        (
            Verdict::NotObserved,
            "Keep watching: assessments are a dry run",
            "Dry run"
        )
    );
    assert_eq!(row.reasons[0].fix, Fix::Project);

    let mut world = World::safe();
    world.paused = true;
    let row = world.web();
    assert_eq!(
        (
            row.verdict,
            row.headline.as_str(),
            row.assessment.label.as_str()
        ),
        (
            Verdict::Behind,
            "Keep watching: observation is behind",
            "Paused"
        )
    );
    assert_eq!(row.reasons[0].fix, Fix::Workers);
}

fn dry_run_source(number: u64) -> TrackedPullRequest {
    TrackedPullRequest {
        id: format!("pr-{number}"),
        project: "app".into(),
        repository_id: "web".into(),
        forge: "fake".into(),
        remote: "org/Web".into(),
        number,
        url: format!("http://fake.invalid/org/Web/pulls/{number}"),
        title: "Update library".into(),
        closed: false,
        handler_id: "renovate".into(),
        observed_head: "a".repeat(40),
        head_observed_at: ago(86_400),
        last_task_id: Some(format!("task-{number}")),
        runs: 1,
        paused: false,
        status: "Shadow assessment recorded; nothing was published".into(),
        hold: None,
        follow_up: None,
        target_conflict: None,
        target_conflict_waived_head: None,
        reevaluations: Default::default(),
        queued_run_task_id: None,
    }
}

#[test]
fn pull_requests_assessed_in_a_dry_run_before_publishing_keep_watching() {
    // The handler publishes now, but two open pull requests keep their dry-run assessment of
    // the same head: nothing reports them.
    let mut world = World::safe();
    world.dry_runs = vec![dry_run_source(1), dry_run_source(2)];
    let row = world.web();
    assert_eq!(
        (
            row.verdict,
            row.headline.as_str(),
            row.assessment.label.as_str(),
            row.assessment.detail.as_deref()
        ),
        (
            Verdict::NotObserved,
            "Keep watching: assessments are a dry run",
            "Dry run",
            Some("2 open pull requests")
        )
    );
    assert_eq!(
        texts(&row),
        [
            "2 open pull requests were assessed in a dry run, which raises no review or merge \
          item; evaluate them again to publish."
        ]
    );
    assert_eq!(row.reasons[0].fix, Fix::IncomingChanges);
    // Ones that give an item anyway, that a person paused, or of another repository, do not.
    let mut held = dry_run_source(1);
    held.hold = Some(Hold::new(HoldReason::Question, "A question"));
    let mut paused = dry_run_source(2);
    paused.paused = true;
    let mut conflicting = dry_run_source(3);
    conflicting.target_conflict = Some(artidezi_store::model::TargetConflict {
        head: "a".repeat(40),
        target: "b".repeat(40),
        paths: vec![],
    });
    let mut other = dry_run_source(4);
    other.repository_id = "docs".into();
    world.dry_runs = vec![held, paused, conflicting, other];
    assert_eq!(world.web().verdict, Verdict::Safe);
}

#[test]
fn without_assessing_handlers_bot_pull_requests_arrive_from_people() {
    let mut world = World::safe();
    world.app_discovery().handlers[0].action = PullRequestAction::Ignore;
    let row = world.web();
    assert_eq!(
        (row.assessment.state, row.assessment.label.as_str()),
        (CheckState::Neutral, "Not assessed")
    );
    assert_eq!(row.verdict, Verdict::Safe);
    // Nothing to assess also means nothing paused.
    world.paused = true;
    assert_eq!(world.web().verdict, Verdict::Safe);
}

#[test]
fn projects_that_do_not_observe_a_kind_are_not_fully_observed() {
    let mut world = World::safe();
    world.observe_app(serde_json::json!({"people": false}));
    let row = world.web();
    assert_eq!(
        (
            row.verdict,
            row.headline.as_str(),
            row.people.label.as_str()
        ),
        (
            Verdict::NotObserved,
            "Keep watching: not fully observed",
            "Off"
        )
    );
    // Activity from people is then not asked of the digests either.
    assert_eq!(
        row.digests[0].kinds,
        [AttentionKind::Decision, AttentionKind::Stuck]
    );
    assert!(row.missing.is_empty());

    let mut world = World::safe();
    // Leaving Renovate out is the project's choice, such as for a repository without it.
    world.observe_app(serde_json::json!({"renovate": false}));
    let row = world.web();
    assert_eq!(
        (
            row.verdict,
            row.renovate.state,
            row.renovate.label.as_str(),
            row.people.state
        ),
        (
            Verdict::Safe,
            CheckState::Neutral,
            "Not observed by choice",
            CheckState::Covered
        )
    );
}

#[test]
fn a_repository_without_a_renovate_dashboard_is_not_covered() {
    let mut world = World::safe();
    world.set_signal(SIGNAL_RENOVATE, |signal| {
        signal.status = SignalStatus::Unknown;
    });
    let row = world.web();
    assert_eq!(
        (
            row.verdict,
            row.headline.as_str(),
            row.renovate.label.as_str()
        ),
        (
            Verdict::NotObserved,
            "Keep watching: Renovate health unknown",
            "No dashboard"
        )
    );
    assert_eq!(row.reasons[0].fix, Fix::RenovateDashboard);

    // A current signal from a configuration issue alone says nothing about a stopped Renovate.
    let mut world = World::safe();
    world.repositories[0].renovate = RenovateHealth {
        config_error: Some(7),
        config_error_since: Some(ago(3_600)),
        ..RenovateHealth::default()
    };
    let row = world.web();
    assert_eq!(
        (row.verdict, row.renovate.state, row.renovate.label.as_str()),
        (Verdict::NotObserved, CheckState::Gap, "No dashboard")
    );
    assert_eq!(row.reasons[0].fix, Fix::RenovateDashboard);
}

#[test]
fn unread_target_branches_of_bot_pull_requests_hold_people_back() {
    // An unread target counts as the configured branch, so a retargeted bot pull request could
    // go without its "not assessed" item meanwhile.
    for status in [SignalStatus::CatchingUp, SignalStatus::Failing] {
        let mut world = World::safe();
        world.set_signal(SIGNAL_TARGETS, |signal| {
            signal.status = status;
            signal.detail = Some("6 bot pull requests' target branches to read".into());
        });
        let row = world.web();
        assert_eq!(
            (row.verdict, row.people.state, row.renovate.state),
            (Verdict::Behind, CheckState::Behind, CheckState::Covered),
            "{status:?}"
        );
        assert!(
            texts(&row)[0].starts_with("Bot pull requests’ target branches"),
            "{:?}",
            texts(&row)
        );
    }
    // A repository observed before target branches had a signal waits for its next pass.
    let mut world = World::safe();
    world
        .signals
        .retain(|signal| signal.signal != SIGNAL_TARGETS);
    let row = world.web();
    assert_eq!(
        (row.verdict, texts(&row)),
        (
            Verdict::Behind,
            vec!["Bot pull requests’ target branches have not been read yet."]
        )
    );
}

#[test]
fn stale_listings_hold_back_every_signal_once() {
    let mut world = World::safe();
    // Three intervals of ten minutes is the limit; a minute more is behind.
    world.set_signal(SIGNAL_THREADS, |signal| {
        signal.last_success_at = Some(ago(1_800));
    });
    assert_eq!(world.web().verdict, Verdict::Safe);
    world.set_signal(SIGNAL_THREADS, |signal| {
        signal.last_success_at = Some(ago(1_860));
    });
    let row = world.web();
    assert_eq!(
        (row.verdict, row.headline.as_str()),
        (Verdict::Behind, "Keep watching: observation is behind")
    );
    assert_eq!(
        (row.people.label.as_str(), row.renovate.label.as_str()),
        ("Stale", "Stale")
    );
    assert_eq!(
        row.people.detail.as_deref(),
        Some("Last read 31 minutes ago")
    );
    assert_eq!(
        texts(&row),
        ["Issues and pull requests were last read 31 minutes ago."]
    );

    // A long interval stretches the limit.
    world.config.instance.attention.observation.interval_seconds = 3_600;
    assert_eq!(world.web().verdict, Verdict::Safe);
}

#[test]
fn failing_unsupported_and_catching_up_signals_are_behind() {
    let mut world = World::safe();
    world.set_signal(SIGNAL_THREADS, |signal| {
        signal.status = SignalStatus::Failing;
        signal.last_success_at = Some(ago(7_200));
        signal.detail = Some("HTTP 502".into());
    });
    let row = world.web();
    assert_eq!(
        (row.verdict, row.people.label.as_str()),
        (Verdict::Behind, "Failing")
    );
    assert_eq!(
        texts(&row),
        ["Issues and pull requests cannot be read, last read 2 hours ago: HTTP 502."]
    );

    let mut world = World::safe();
    for name in [
        SIGNAL_THREADS,
        SIGNAL_COMMENTS,
        SIGNAL_REVIEWS,
        SIGNAL_RENOVATE,
    ] {
        world.set_signal(name, |signal| {
            signal.status = SignalStatus::Unsupported;
            signal.detail = Some("the GitHub App lacks Issues: Read".into());
        });
    }
    let row = world.web();
    assert_eq!(
        (
            row.verdict,
            row.people.label.as_str(),
            row.renovate.label.as_str()
        ),
        (Verdict::Behind, "Unsupported", "Unsupported")
    );
    assert_eq!(
        texts(&row),
        [
            "Issues and pull requests cannot be read with this forge’s credentials: the GitHub \
             App lacks Issues: Read."
        ]
    );

    let mut world = World::safe();
    world.set_signal(SIGNAL_COMMENTS, |signal| {
        signal.status = SignalStatus::CatchingUp;
        signal.detail = Some("4 threads' history to read".into());
    });
    let row = world.web();
    assert_eq!(
        (row.verdict, row.people.label.as_str(), row.renovate.state),
        (Verdict::Behind, "Catching up", CheckState::Covered)
    );

    // A signal nobody reads now is not fresh, even when its project wants it.
    let mut world = World::safe();
    world.set_signal(SIGNAL_REVIEWS, |signal| {
        signal.status = SignalStatus::NotObserved;
    });
    let row = world.web();
    assert_eq!(
        (row.verdict, row.people.label.as_str()),
        (Verdict::Behind, "Not read yet")
    );
}

#[test]
fn repositories_not_read_yet_are_behind() {
    let mut world = World::safe();
    world.repositories.clear();
    world.signals.clear();
    let row = world.web();
    assert_eq!(
        (
            row.verdict,
            row.people.label.as_str(),
            row.renovate.label.as_str()
        ),
        (Verdict::Behind, "Not read yet", "Not read yet")
    );
    assert_eq!(
        texts(&row),
        ["Issues and pull requests have not been read yet."]
    );

    // A forge that never answered says so.
    let mut world = World::safe();
    world.repositories.clear();
    world.set_signal(SIGNAL_THREADS, |signal| {
        signal.status = SignalStatus::Failing;
        signal.last_success_at = None;
        signal.detail = Some("connection refused".into());
    });
    let row = world.web();
    assert_eq!(
        (row.verdict, row.people.label.as_str()),
        (Verdict::Behind, "Failing")
    );
    assert_eq!(
        texts(&row),
        ["Issues and pull requests cannot be read, never read successfully: connection refused."]
    );

    // Listed, but people's activity not enrolled yet.
    let mut world = World::safe();
    world.repositories[0].people_enrolled_at = None;
    let row = world.web();
    assert_eq!(
        (row.verdict, row.renovate.state),
        (Verdict::Behind, CheckState::Covered)
    );
    assert_eq!(texts(&row), ["Comments have not been read yet."]);

    // Missing signals fail closed too.
    let mut world = World::safe();
    world
        .signals
        .retain(|signal| signal.signal != SIGNAL_RENOVATE);
    let row = world.web();
    assert_eq!(
        (row.verdict, texts(&row)),
        (
            Verdict::Behind,
            vec!["Renovate health has not been checked yet."]
        )
    );
}

#[test]
fn renovate_health_may_be_as_old_as_its_own_interval() {
    let mut world = World::safe();
    // Six hours between checks plus the listing's thirty minutes.
    world.set_signal(SIGNAL_RENOVATE, |signal| {
        signal.last_success_at = Some(ago(21_600 + 1_800));
    });
    assert_eq!(world.web().verdict, Verdict::Safe);
    world.set_signal(SIGNAL_RENOVATE, |signal| {
        signal.last_success_at = Some(ago(21_600 + 1_860));
    });
    let row = world.web();
    assert_eq!(
        (row.verdict, row.renovate.label.as_str(), row.people.state),
        (Verdict::Behind, "Stale", CheckState::Covered)
    );
    assert_eq!(
        texts(&row),
        ["Renovate health was last checked 6 hours ago."]
    );
}

#[test]
fn threads_too_long_to_follow_are_not_fully_observed() {
    let mut world = World::safe();
    world.overflowing.insert(WEB.into(), 2);
    let row = world.web();
    assert_eq!(
        (row.verdict, row.people.label.as_str()),
        (Verdict::NotObserved, "Long threads")
    );
    assert_eq!(
        texts(&row),
        ["2 open threads have more than 500 replies, too many to follow, and give no item."]
    );
}

#[test]
fn missing_digests_and_kinds_name_what_to_add() {
    let mut world = World::safe();
    world.subscriptions.clear();
    world.digests.clear();
    let row = world.web();
    assert_eq!(
        (row.verdict, row.headline.as_str(), &row.reasons[0].fix),
        (Verdict::Digest, "Add a digest", &Fix::NewSubscription)
    );
    assert_eq!(row.missing.len(), 3);

    let mut world = World::safe();
    world.subscriptions[0].kinds = vec![AttentionKind::Decision, AttentionKind::Stuck];
    let row = world.web();
    assert_eq!(
        (row.verdict, row.headline.as_str(), &row.reasons[0].fix),
        (
            Verdict::Digest,
            "Add “From people” to a digest",
            &Fix::Subscription("daily".into())
        )
    );
    assert_eq!(row.missing, [AttentionKind::People]);

    // Kinds may come from several digests; System items never matter.
    let mut world = World::safe();
    world.subscriptions[0].kinds = vec![AttentionKind::Decision];
    let mut weekly = subscription("weekly", SubscriptionScope::Only, &["app"]);
    weekly.kinds = vec![AttentionKind::Stuck];
    world.subscriptions.push(weekly);
    assert_eq!(world.web().headline, "Add “From people” to a digest");
    world.subscriptions[1].kinds.push(AttentionKind::People);
    assert_eq!(world.web().verdict, Verdict::Safe);
    world.subscriptions[0].kinds = vec![AttentionKind::System];
    assert_eq!(world.web().headline, "Add “Needs a decision” to a digest");
    world.subscriptions[1].kinds = vec![AttentionKind::System];
    assert_eq!(
        world.web().headline,
        "Add “Needs a decision”, “From people” and “Stuck” to a digest"
    );
}

#[test]
fn digests_that_cannot_deliver_do_not_count() {
    fn paused(world: &mut World) {
        world.subscriptions[0].enabled = false;
    }
    fn failed(world: &mut World) {
        world.digests[0].state = DigestState::Failed;
    }
    fn retrying(world: &mut World) {
        world.digests[0].state = DigestState::Pending;
        world.digests[0].attempts = 2;
    }
    fn no_address(world: &mut World) {
        world.destinations.email = Some(crate::digests::Unavailable::NoAddress);
    }
    // The subscription records its failure until a message is accepted, also once the failed
    // batch is forgotten or the latest batch is cancelled for having nothing new.
    fn error_recorded(world: &mut World) {
        world.digests[0].state = DigestState::Cancelled;
        world.subscriptions[0].last_error = Some("connection refused".into());
    }
    fn error_without_batch(world: &mut World) {
        world.digests.clear();
        world.subscriptions[0].last_error = Some("connection refused".into());
    }
    type Case = (fn(&mut World), &'static str, &'static str);
    let cases: [Case; 6] = [
        (
            paused,
            "Keep watching: your digest is paused",
            "Your digest “Digest daily” is paused.",
        ),
        (
            failed,
            "Keep watching: your digest is not delivered",
            "Your digest “Digest daily” could not be sent.",
        ),
        (
            retrying,
            "Keep watching: your digest is not delivered",
            "Your digest “Digest daily” could not be sent.",
        ),
        (
            no_address,
            "Keep watching: digests are not sent",
            "Digests are not sent: your account has no email address.",
        ),
        (
            error_recorded,
            "Keep watching: your digest is not delivered",
            "Your digest “Digest daily” could not be sent.",
        ),
        (
            error_without_batch,
            "Keep watching: your digest is not delivered",
            "Your digest “Digest daily” could not be sent.",
        ),
    ];
    for (change, headline, text) in cases {
        let mut world = World::safe();
        change(&mut world);
        let row = world.web();
        assert_eq!(
            (row.verdict, row.headline.as_str(), texts(&row)),
            (Verdict::Delivery, headline, vec![text])
        );
        assert_eq!(row.reasons[0].fix, Fix::Notifications);
        // Another working digest with the same kinds makes it irrelevant; without an address, a
        // second digest is no better, and the reason is given once.
        if world.destinations != DestinationStatus::default() {
            let mut people = subscription("people", SubscriptionScope::All, &[]);
            people.kinds = vec![AttentionKind::People];
            world.subscriptions[0].kinds = vec![AttentionKind::Decision, AttentionKind::Stuck];
            world.subscriptions.push(people);
            assert_eq!(texts(&world.web()), [text]);
        } else {
            world
                .subscriptions
                .push(subscription("other", SubscriptionScope::All, &[]));
            assert_eq!(world.web().verdict, Verdict::Safe, "{headline}");
        }
    }
    // A pending first attempt is not a failure.
    let mut world = World::safe();
    world.digests[0].state = DigestState::Pending;
    world.digests[0].attempts = 0;
    assert_eq!(world.web().verdict, Verdict::Safe);
}

#[test]
fn each_digest_is_judged_by_its_own_destination() {
    use crate::digests::Unavailable;
    // Email is gone, but an ntfy digest with the same kinds still delivers.
    let mut world = World::safe();
    world.destinations.email = Some(Unavailable::EmailOff);
    let mut push = subscription("push", SubscriptionScope::All, &[]);
    push.destination = DigestDestination::Ntfy;
    world.subscriptions.push(push);
    let row = world.web();
    assert_eq!(row.verdict, Verdict::Safe);
    assert_eq!(
        row.digests
            .iter()
            .map(|digest| (digest.destination, digest.health))
            .collect::<Vec<_>>(),
        [
            (DigestDestination::Email, DigestHealth::Unsendable),
            (DigestDestination::Ntfy, DigestHealth::Working)
        ]
    );
    // Without a topic, the ntfy digest says why it is not sent.
    world.subscriptions.remove(0);
    world.destinations.ntfy = Some(Unavailable::NoTopic);
    let row = world.web();
    assert_eq!(
        (row.verdict, texts(&row)),
        (
            Verdict::Delivery,
            vec!["Digests are not sent: your account has no ntfy topic."]
        )
    );
    assert_eq!(row.reasons[0].fix, Fix::Notifications);
}

#[test]
fn digests_from_a_newer_controller_fail_closed() {
    // A destination this controller does not know.
    let mut world = World::safe();
    world.subscriptions[0].destination = DigestDestination::Unknown;
    let row = world.web();
    assert_eq!(
        (row.verdict, row.digests[0].health),
        (Verdict::Delivery, DigestHealth::Unknown)
    );
    let mut world = World::safe();
    world.subscriptions[0].cadence = DigestCadence::Unknown;
    let row = world.web();
    assert_eq!(
        (row.verdict, row.digests[0].health),
        (Verdict::Delivery, DigestHealth::Unknown)
    );
    assert_eq!(row.reasons[0].fix, Fix::Subscription("daily".into()));
    // An unknown scope includes nothing.
    let mut world = World::safe();
    world.subscriptions[0].scope = SubscriptionScope::Unknown;
    let row = world.web();
    assert_eq!(
        (row.verdict, row.headline.as_str()),
        (Verdict::Digest, "Add a digest")
    );
}

#[test]
fn projects_left_out_of_digests_are_the_users_choice() {
    for (scope, projects) in [
        (SubscriptionScope::Only, vec!["lib"]),
        (SubscriptionScope::Except, vec!["app"]),
    ] {
        let mut world = World::safe();
        world.subscriptions = vec![subscription("mine", scope, &projects)];
        // The user's choice outranks observation that is behind.
        world.signals.clear();
        let row = world.web();
        assert_eq!(
            (row.verdict, row.headline.as_str()),
            (Verdict::Choice, "Your choice")
        );
        assert_eq!(
            texts(&row)[0],
            "Your digests leave out app, for example “Digest mine”."
        );
        assert_eq!(row.reasons[0].fix, Fix::Subscription("mine".into()));
        assert!(row.digests.is_empty());
    }
    // A paused digest that excludes the project is no choice: the user is not getting digests.
    let mut world = World::safe();
    world.subscriptions = vec![subscription("mine", SubscriptionScope::Except, &["app"])];
    world.subscriptions[0].enabled = false;
    assert_eq!(world.web().headline, "Add a digest");
}

#[test]
fn rows_cover_readable_projects_only_grouped_by_project() {
    let mut world = World::safe();
    world.projects = vec!["lib".into(), "app".into(), "gone".into(), "app".into()];
    let rows: Vec<(String, String)> = world
        .rows()
        .into_iter()
        .map(|row| (row.project, row.repository_id))
        .collect();
    assert_eq!(
        rows,
        [
            ("app".to_owned(), "docs".to_owned()),
            ("app".to_owned(), "web".to_owned()),
            ("lib".to_owned(), "core".to_owned()),
        ]
    );
    world.projects = vec!["lib".into()];
    let rows = world.rows();
    assert_eq!(rows.len(), 1);
    // `lib`'s repository was never read: it is behind, not borrowed from `app`'s.
    assert_eq!(rows[0].verdict, Verdict::Behind);
}

#[test]
fn reasons_are_listed_worst_first() {
    let mut world = World::safe();
    world.subscriptions[0].kinds = vec![AttentionKind::Decision, AttentionKind::Stuck];
    world.set_signal(SIGNAL_REVIEWS, |signal| {
        signal.status = SignalStatus::CatchingUp;
    });
    world.set_signal(SIGNAL_RENOVATE, |signal| {
        signal.status = SignalStatus::Unknown;
    });
    let row = world.web();
    let verdicts: Vec<Verdict> = row.reasons.iter().map(|reason| reason.verdict).collect();
    assert_eq!(
        verdicts,
        [Verdict::NotObserved, Verdict::Behind, Verdict::Digest]
    );
    assert_eq!(row.headline, "Keep watching: Renovate health unknown");
}
