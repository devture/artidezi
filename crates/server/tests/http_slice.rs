// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! The vertical slice over HTTP: an orchestrator served by axum on a random port, a task created
//! through the admin API, and the standalone worker daemon leasing, running (fake harness),
//! uploading and reporting through the worker API. Also the token boundaries.

use artidezi_contract::time::{SignedDuration, Timestamp};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use artidezi_forge::ForgeAdapter;
use artidezi_forge::fake::FakeForge;
use artidezi_orchestrator::Orchestrator;
use artidezi_server::{AppState, SharedState, Tokens, router_with_ui, ui::UiConfig};
use artidezi_store::db::{UiGrant, UiUser};
use artidezi_worker::{Daemon, DaemonConfig, WorkerConfig};
use git2::{Oid, Repository};

#[path = "support/responsiveness.rs"]
mod responsiveness;

#[path = "support/improvements_ui.rs"]
mod improvements_ui;

const CONFIG: &str = r#"
schema_version: 1
instance:
  name: http-test
  bot_identity: {name: ArtiDezi, email: bot@artidezi.invalid}
  data_dir: /overridden
  admin_token_ref: admin-token
model_endpoints:
  fake: {provider: none, auth_mode: none, credential_ref: none}
worker_pools:
  personal: {harness_sandbox: disabled, harnesses: [fake], workers: {w1: {token_ref: worker-token}, w2: {token_ref: worker-2-token}}}
agent_profiles:
  fake: {harness: fake, harness_version_constraint: "*", model: none, model_endpoint: fake, worker_pool: personal}
forges:
  fake: {provider: fake, api_base_url: http://fake.invalid, credential_ref: none, bot_login: "artidezi[bot]"}
projects:
  roles:
    description: A role.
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
      role:
        forge: fake
        remote: org/role
        branch: main
        description: The role.
        agent_access: read_write
        verification_recipe:
          - {name: changes-exist, command: [test, -f, CHANGES.md], timeout_seconds: 10}
"#;

fn seed(repo: &Repository, parent: Option<Oid>, file: &str, content: &str, msg: &str) -> Oid {
    let mut builder = match parent {
        Some(p) => repo
            .treebuilder(Some(&repo.find_commit(p).unwrap().tree().unwrap()))
            .unwrap(),
        None => repo.treebuilder(None).unwrap(),
    };
    let blob = repo.blob(content.as_bytes()).unwrap();
    builder.insert(file, blob, 0o100644).unwrap();
    let tree = repo.find_tree(builder.write().unwrap()).unwrap();
    let sig = git2::Signature::now("Upstream", "up@invalid").unwrap();
    let parents: Vec<git2::Commit> = parent
        .map(|p| repo.find_commit(p).unwrap())
        .into_iter()
        .collect();
    let parent_refs: Vec<&git2::Commit> = parents.iter().collect();
    repo.commit(
        Some("refs/heads/main"),
        &sig,
        &sig,
        msg,
        &tree,
        &parent_refs,
    )
    .unwrap()
}

fn proposal_script() -> String {
    let json = r#"{"schema_version": 1, "outcome": "proposal", "summary": "Recorded a change over HTTP.",
 "repositories": [{"id": "role", "changed": true, "head_commit": "HEADSHA"}]}"#;
    format!(
        "#!/bin/sh\nset -e\n\
         echo \"change by $ARTIDEZI_ATTEMPT_ID\" >> CHANGES.md\n\
         git add CHANGES.md\n\
         git commit -q -m \"Record change for $ARTIDEZI_ATTEMPT_ID\"\n\
         HEAD=$(git rev-parse HEAD)\n\
         printf '%s' '{}' > \"$ARTIDEZI_RESULT_PATH\"\n\
         sed -i \"s/HEADSHA/$HEAD/\" \"$ARTIDEZI_RESULT_PATH\"\n",
        json.replace('\'', "'\\''")
    )
}

struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    base_url: String,
    forge: FakeForge,
    state: SharedState,
    gate: Arc<responsiveness::Gate>,
}

async fn world() -> World {
    world_with_ui(None).await
}

async fn world_with_ui(ui: Option<UiConfig>) -> World {
    world_with_lease_ttl(ui, Duration::from_secs(60)).await
}

async fn world_with_lease_ttl(ui: Option<UiConfig>, lease_ttl: Duration) -> World {
    world_configured(ui, lease_ttl, |_| {}).await
}

async fn world_with_setup(ui: Option<UiConfig>, setup: impl FnOnce(&mut Orchestrator)) -> World {
    world_configured(ui, Duration::from_secs(60), setup).await
}

async fn world_configured(
    ui: Option<UiConfig>,
    lease_ttl: Duration,
    setup: impl FnOnce(&mut Orchestrator),
) -> World {
    world_configured_with(
        ui,
        lease_ttl,
        artidezi_config::parse(CONFIG).unwrap(),
        setup,
    )
    .await
}

async fn world_configured_with(
    ui: Option<UiConfig>,
    lease_ttl: Duration,
    config: artidezi_config::Config,
    setup: impl FnOnce(&mut Orchestrator),
) -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let forge = FakeForge::new(&root.join("forge"));
    let repo = forge.ensure_repository("org/role").unwrap();
    seed(&repo, None, "README.md", "role\n", "Initial");
    let other_repo = forge.ensure_repository("org/other").unwrap();
    seed(&other_repo, None, "README.md", "other\n", "Initial");

    let mut forges: BTreeMap<String, Box<dyn ForgeAdapter>> = BTreeMap::new();
    let gate = Arc::new(responsiveness::Gate::default());
    forges.insert(
        "fake".into(),
        Box::new(responsiveness::GatedForge {
            inner: forge.clone(),
            gate: gate.clone(),
        }),
    );
    let mut orchestrator = Orchestrator::open(config, &root.join("data"), forges).unwrap();
    setup(&mut orchestrator);
    if ui.is_some() {
        orchestrator
            .db
            .create_ui_user(&test_ui_user(
                "test-admin",
                "Test admin",
                true,
                BTreeMap::new(),
            ))
            .unwrap();
    }
    let state: SharedState = Arc::new(AppState::new(
        orchestrator,
        Tokens {
            workers: vec![
                worker_token("w1", "worker-secret"),
                worker_token("w2", "worker-2-secret"),
            ],
            admin: "admin-secret".into(),
        },
        lease_ttl,
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let app = router_with_ui(state.clone(), ui);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    World {
        _dir: dir,
        root,
        base_url,
        forge,
        state,
        gate,
    }
}

fn worker_token(id: &str, token: &str) -> artidezi_server::WorkerToken {
    artidezi_server::WorkerToken {
        worker_pool: "personal".into(),
        worker_id: id.into(),
        token: token.into(),
    }
}

async fn reopen_with_ui(w: &World, config: artidezi_config::Config, ui: UiConfig) -> String {
    let mut forges: BTreeMap<String, Box<dyn ForgeAdapter>> = BTreeMap::new();
    forges.insert("fake".into(), Box::new(w.forge.clone()));
    let state = Arc::new(AppState::new(
        Orchestrator::open(config, &w.root.join("data"), forges).unwrap(),
        Tokens {
            workers: Vec::new(),
            admin: "admin-secret".into(),
        },
        Duration::from_secs(60),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = router_with_ui(state, Some(ui));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn admin(
    base: &str,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
    token: &str,
) -> (u16, serde_json::Value) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(8)))
        .http_status_as_error(false)
        .build()
        .into();
    let url = format!("{base}{path}");
    let mut response = match (method, body) {
        ("GET", _) => agent
            .get(&url)
            .header("Authorization", &format!("Bearer {token}"))
            .call()
            .unwrap(),
        ("POST", Some(b)) => agent
            .post(&url)
            .header("Authorization", &format!("Bearer {token}"))
            .send_json(b)
            .unwrap(),
        ("POST", None) => agent
            .post(&url)
            .header("Authorization", &format!("Bearer {token}"))
            .send_empty()
            .unwrap(),
        _ => unreachable!(),
    };
    let status = response.status().as_u16();
    let bytes = response.body_mut().read_to_vec().unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    (
        status,
        serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)),
    )
}

fn daemon(w: &World, token: &str) -> Daemon {
    daemon_running(w, token, &proposal_script())
}

fn daemon_running(w: &World, token: &str, agent: &str) -> Daemon {
    let script = w.root.join("agent.sh");
    fs::write(&script, agent).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    Daemon::new(DaemonConfig {
        orchestrator_url: w.base_url.clone(),
        allow_insecure_orchestrator_url: false,
        token: token.into(),
        worker: WorkerConfig {
            worker_pool: "personal".into(),
            worker_id: "w1".into(),
            workspaces_root: w.root.join("workspaces"),
            credentials_root: None,
            max_log_bytes: 65536,
            system_tmp_dirs: vec![],
            retained_workspace_max_age: None,
            min_free_disk_bytes: None,
        },
        poll_interval: Duration::from_millis(10),
        tags: vec![],
        codex_binary: None,
        pi_binary: None,
        claude_binary: None,
        fake_script: Some(script),
    })
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_daemon_completes_a_task_over_http() {
    let w = world().await;
    let base = w.base_url.clone();

    // Admin creates a task.
    let (status, task) = admin(
        &base,
        "POST",
        "/admin/v1/tasks",
        Some(
            serde_json::json!({"project": "roles", "instructions": "Record a change.", "created_by": "slavi"}),
        ),
        "admin-secret",
    );
    assert_eq!(status, 200, "{task}");
    let task_id = task["id"].as_str().unwrap().to_owned();
    assert_eq!(task["state"], "working");

    // The worker daemon does one iteration against the live server.
    let d = daemon(&w, "worker-secret");
    let had_work = tokio::task::spawn_blocking(move || d.run_once())
        .await
        .unwrap()
        .unwrap();
    assert!(had_work);
    assert!(
        !w.state
            .orchestrator
            .lock()
            .unwrap()
            .db
            .artifact_uploads()
            .unwrap()
            .is_empty()
    );

    let (status, detail) = admin(
        &base,
        "GET",
        &format!("/admin/v1/tasks/{task_id}"),
        None,
        "admin-secret",
    );
    assert_eq!(status, 200);
    assert_eq!(detail["task"]["state"], "awaiting_review", "{detail}");
    assert_eq!(
        detail["attempts"][0]["state"], "valid",
        "{}",
        detail["attempts"][0]
    );
    assert_eq!(detail["merge_requests"].as_array().unwrap().len(), 1);
    let mr_number = detail["merge_requests"][0]["number"].as_u64().unwrap();
    let info = w.forge.get_merge_request("org/role", mr_number).unwrap();
    assert!(
        info.body.contains("Recorded a change over HTTP"),
        "{}",
        info.body
    );
    let kinds: Vec<&str> = detail["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"attempt.leased"), "{kinds:?}");
    assert!(kinds.contains(&"merge_request.published"), "{kinds:?}");

    // Nothing left to lease; the workspace was destroyed.
    let d = daemon(&w, "worker-secret");
    assert!(
        !tokio::task::spawn_blocking(move || d.run_once())
            .await
            .unwrap()
            .unwrap()
    );
    assert!(
        fs::read_dir(w.root.join("workspaces"))
            .unwrap()
            .flatten()
            .all(|e| e.file_name() == "inputs")
    );

    // Revision through the admin API, processed by another daemon iteration.
    let (status, attempt) = admin(
        &base,
        "POST",
        &format!("/admin/v1/tasks/{task_id}/revisions"),
        Some(serde_json::json!({"feedback": "Once more, please.", "actor": "slavi"})),
        "admin-secret",
    );
    assert_eq!(status, 200, "{attempt}");
    assert_eq!(attempt["number"], 2);
    let d = daemon(&w, "worker-secret");
    assert!(
        tokio::task::spawn_blocking(move || d.run_once())
            .await
            .unwrap()
            .unwrap()
    );
    let (_, detail) = admin(
        &base,
        "GET",
        &format!("/admin/v1/tasks/{task_id}"),
        None,
        "admin-secret",
    );
    assert_eq!(detail["attempts"].as_array().unwrap().len(), 2);
    assert_eq!(detail["attempts"][1]["state"], "valid");
    assert_eq!(detail["task"]["state"], "awaiting_review");

    // A human merges on the forge; the maintenance tick notices.
    let info = w.forge.get_merge_request("org/role", mr_number).unwrap();
    w.forge
        .merge(
            "org/role",
            mr_number,
            &info.head_commit,
            artidezi_forge::MergeMethod::Merge,
        )
        .unwrap();
    let (status, report) = admin(&base, "POST", "/admin/v1/tick", None, "admin-secret");
    assert_eq!(status, 200, "{report}");
    let (_, detail) = admin(
        &base,
        "GET",
        &format!("/admin/v1/tasks/{task_id}"),
        None,
        "admin-secret",
    );
    assert_eq!(detail["task"]["state"], "done");

    // Closing a done task is rejected (terminal state).
    let (status, _) = admin(
        &base,
        "POST",
        &format!("/admin/v1/tasks/{task_id}/close"),
        Some(serde_json::json!({"actor": "slavi"})),
        "admin-secret",
    );
    assert_eq!(status, 409);

    // Trying a fix again needs a row that qualifies.
    let (status, body) = admin(
        &base,
        "POST",
        "/admin/v1/improvements/imp_unknown/try-again",
        Some(serde_json::json!({"actor": "slavi"})),
        "admin-secret",
    );
    assert_eq!(status, 400, "{body}");

    // The list leaves out what only the task itself needs, and filters combine.
    assert_eq!(detail["task"]["instructions"], "Record a change.");
    let list = |query: &str| {
        admin(
            &base,
            "GET",
            &format!("/admin/v1/tasks{query}"),
            None,
            "admin-secret",
        )
    };
    for query in [
        "",
        "?limit=1",
        "?project=roles",
        "?state=done&project=roles&limit=5",
    ] {
        let (status, tasks) = list(query);
        assert_eq!(status, 200, "{tasks}");
        let tasks = tasks.as_array().unwrap();
        assert_eq!(tasks.len(), 1, "{query}");
        assert_eq!(tasks[0]["id"], task_id.as_str());
        assert!(tasks[0].get("instructions").is_none());
        assert!(tasks[0].get("policy_snapshot").is_none());
    }
    for query in ["?state=working", "?project=absent"] {
        assert_eq!(list(query), (200, serde_json::json!([])), "{query}");
    }
    for query in ["?limit=0", "?state=queued"] {
        assert_eq!(list(query).0, 400, "{query}");
    }
    let _ = &w.state;
}

#[tokio::test(flavor = "multi_thread")]
async fn ui_task_list_totals_recorded_usage_across_attempts() {
    let w = world_with_ui(Some(UiConfig::new(false))).await;
    let (status, task) = admin(
        &w.base_url,
        "POST",
        "/admin/v1/tasks",
        Some(
            serde_json::json!({"project": "roles", "instructions": "Record usage.", "created_by": "test-admin"}),
        ),
        "admin-secret",
    );
    assert_eq!(status, 200);
    let task_id = task["id"].as_str().unwrap();
    let cookie = login_browser(&w.base_url);
    let (_, _, pending) = browser_request(&w.base_url, "/tasks", Some(&cookie), None, None);
    assert!(!pending.contains("Total input across recorded attempts"));

    for (input, output, expected_input, expected_output) in
        [(1234, 56, "1.2k", "56"), (2000, 200, "3.2k", "256")]
    {
        let worker = daemon(&w, "worker-secret");
        let script = w.root.join("agent.sh");
        let mut source = fs::read_to_string(&script).unwrap();
        source.push_str(&format!(
            "\necho input_tokens={input}\necho output_tokens={output}\n"
        ));
        fs::write(&script, source).unwrap();
        assert!(
            tokio::task::spawn_blocking(move || worker.run_once())
                .await
                .unwrap()
                .unwrap()
        );
        let (_, _, page) = browser_request(&w.base_url, "/tasks", Some(&cookie), None, None);
        assert!(page.contains(&format!("↑ {expected_input} tok.")));
        assert!(page.contains(&format!("↓ {expected_output} tok.")));
        if input == 1234 {
            let (status, _) = admin(
                &w.base_url,
                "POST",
                &format!("/admin/v1/tasks/{task_id}/revisions"),
                Some(serde_json::json!({"feedback": "Another pass.", "actor": "test-admin"})),
                "admin-secret",
            );
            assert_eq!(status, 200);
        }
    }

    let (status, _) = admin(
        &w.base_url,
        "POST",
        "/admin/v1/tasks",
        Some(
            serde_json::json!({"project": "roles", "instructions": "No model tokens.", "created_by": "test-admin"}),
        ),
        "admin-secret",
    );
    assert_eq!(status, 200);
    let worker = daemon(&w, "worker-secret");
    let script = w.root.join("agent.sh");
    let mut source = fs::read_to_string(&script).unwrap();
    source.push_str("\necho input_tokens=0\necho output_tokens=0\n");
    fs::write(&script, source).unwrap();
    assert!(
        tokio::task::spawn_blocking(move || worker.run_once())
            .await
            .unwrap()
            .unwrap()
    );
    let (_, _, page) = browser_request(&w.base_url, "/tasks", Some(&cookie), None, None);
    assert!(page.contains(r#"title="Total input across recorded attempts: 0 tokens">↑ 0 tok."#));
    assert!(page.contains(r#"title="Total output across recorded attempts: 0 tokens">↓ 0 tok."#));
}

#[tokio::test(flavor = "multi_thread")]
async fn execution_deadline_refuses_worker_traffic_before_maintenance_runs() {
    let w = world_with_setup(None, |o| {
        o.create_manual_task(
            "roles",
            "Inspect an application update",
            "test",
            &Default::default(),
        )
        .unwrap();
        // Simulate an old controller that kept extending an unhealthy worker's lease.
        o.db.lease_next_attempt(
            "personal",
            "w1",
            SignedDuration::from_hours(3),
            Timestamp::now() - SignedDuration::from_hours(2),
        )
        .unwrap()
        .unwrap();
    })
    .await;
    let (attempt, job, original_expiry) = {
        let o = w.state.orchestrator.lock().unwrap();
        let task = o.db.list_tasks(None).unwrap().remove(0);
        let attempt = o.db.latest_attempt(&task.id).unwrap().unwrap();
        let job = o.load_job(&attempt).unwrap();
        let expiry = o.db.get_lease(&attempt.id).unwrap().unwrap().expires_at;
        (attempt, job, expiry)
    };
    for (path, body) in [
        (
            format!("/worker/v1/attempts/{}/heartbeat", attempt.id),
            serde_json::json!({"worker_id":"w1"}),
        ),
        (
            format!("/worker/v1/attempts/{}/record", attempt.id),
            serde_json::json!({"worker_id":"w1", "record":{}, "artifacts":{}}),
        ),
    ] {
        let (status, body) = admin(&w.base_url, "POST", &path, Some(body), "worker-secret");
        assert_eq!(status, 409, "{body}");
    }
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    let path = format!(
        "{}/worker/v1/attempts/{}/artifacts/{}",
        w.base_url, attempt.id, job.task_document.sha256
    );
    let response = agent
        .get(&path)
        .header("Authorization", "Bearer worker-secret")
        .call()
        .unwrap();
    assert_eq!(response.status(), 409);
    // An exact-hash upload is also rejected; otherwise it could leave stale accepted evidence.
    let response = agent.put(format!("{}/worker/v1/attempts/{}/artifacts/e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855", w.base_url, attempt.id))
        .header("Authorization", "Bearer worker-secret").send(&[] as &[u8]).unwrap();
    assert_eq!(response.status(), 409);
    let o = w.state.orchestrator.lock().unwrap();
    assert_eq!(
        o.db.get_attempt(&attempt.id).unwrap().state,
        artidezi_store::model::AttemptState::Leased
    );
    assert_eq!(
        o.db.get_lease(&attempt.id).unwrap().unwrap().expires_at,
        original_expiry
    );
    assert!(
        o.db.list_merge_requests(&attempt.task_id)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_a_running_task_stops_the_harness_without_uploading_or_publishing() {
    let w = world_with_lease_ttl(None, Duration::from_secs(3)).await;
    let (status, task) = admin(
        &w.base_url,
        "POST",
        "/admin/v1/tasks",
        Some(serde_json::json!({"project":"roles", "instructions":"Wait for cancellation."})),
        "admin-secret",
    );
    assert_eq!(status, 200, "{task}");
    let task_id = task["id"].as_str().unwrap();
    let d = daemon(&w, "worker-secret");
    fs::write(w.root.join("agent.sh"), "#!/bin/sh\necho started > \"$ARTIDEZI_WORKSPACE/out/started\"\necho partial-output\nsleep 60\necho should-not-finish > \"$ARTIDEZI_WORKSPACE/out/finished\"\n").unwrap();
    let worker = tokio::task::spawn_blocking(move || d.run_once());
    let attempt = w
        .state
        .orchestrator
        .lock()
        .unwrap()
        .db
        .latest_attempt(task_id)
        .unwrap()
        .unwrap();
    let workspace = w.root.join("workspaces").join(&attempt.id);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !workspace.join("out/started").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let (status, _) = admin(
        &w.base_url,
        "POST",
        &format!("/admin/v1/tasks/{task_id}/close"),
        Some(serde_json::json!({"actor":"test-admin"})),
        "admin-secret",
    );
    assert_eq!(status, 200);
    assert!(
        tokio::time::timeout(Duration::from_secs(15), worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    );
    assert!(!workspace.join("out/finished").exists());
    assert!(!workspace.join("out/attempt.json").exists());
    assert!(
        fs::read_to_string(workspace.join("out/harness-stdout.log"))
            .unwrap()
            .contains("partial-output")
    );
    let (_, detail) = admin(
        &w.base_url,
        "GET",
        &format!("/admin/v1/tasks/{task_id}"),
        None,
        "admin-secret",
    );
    assert_eq!(detail["task"]["state"], "closed");
    assert_eq!(detail["attempts"][0]["state"], "cancelled");
    assert!(detail["attempts"][0]["attempt_record"].is_null());
    assert!(detail["merge_requests"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn uploads_are_authenticated_and_limited() {
    use sha2::Digest;

    let mut config = artidezi_config::parse(CONFIG).unwrap();
    config.instance.limits.max_upload_bytes = 8;
    config.instance.limits.max_attempt_upload_bytes = 12;
    let w = world_configured_with(None, Duration::from_secs(120), config, |o| {
        o.create_manual_task("roles", "Inspect", "test", &Default::default())
            .unwrap();
        o.db.lease_next_attempt(
            "personal",
            "w1",
            SignedDuration::from_hours(1),
            Timestamp::now(),
        )
        .unwrap()
        .unwrap();
    })
    .await;
    let attempt = {
        let o = w.state.orchestrator.lock().unwrap();
        let task = o.db.list_tasks(None).unwrap().remove(0);
        o.db.latest_attempt(&task.id).unwrap().unwrap()
    };
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    let put = |bytes: &[u8], token: &str| {
        let sha256 = hex::encode(sha2::Sha256::digest(bytes));
        let url = format!(
            "{}/worker/v1/attempts/{}/artifacts/{sha256}",
            w.base_url, attempt.id
        );
        agent
            .put(url)
            .header("Authorization", &format!("Bearer {token}"))
            .send(bytes)
            .unwrap()
            .status()
            .as_u16()
    };

    assert_eq!(put(b"12345678", "wrong"), 403);
    assert_eq!(put(b"123456789", "worker-secret"), 413);
    assert_eq!(put(b"12345678", "worker-secret"), 200);
    assert_eq!(put(b"12345678", "worker-secret"), 200);
    assert_eq!(put(b"abcdefgh", "worker-secret"), 413);

    let temp = w.root.join("data/artifacts/tmp");
    assert_eq!(std::fs::read_dir(temp).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn incompatible_workers_leave_attempts_queued_for_capable_ones() {
    let w = world_with_setup(None, |o| {
        o.create_manual_task("roles", "Inspect", "test", &Default::default())
            .unwrap();
    })
    .await;
    let lease = |name: &str| {
        serde_json::json!({
            "worker_pool": "personal",
            "worker_id": "w1",
            "supported_job_schema_versions": artidezi_contract::job::SUPPORTED_JOB_SCHEMA_VERSIONS,
            "harnesses": [{"name": name, "version": "1.0.0"}],
        })
    };

    let (status, _) = admin(
        &w.base_url,
        "POST",
        "/worker/v1/lease",
        Some(lease("codex")),
        "worker-secret",
    );
    assert_eq!(status, 204);

    let (status, leased) = admin(
        &w.base_url,
        "POST",
        "/worker/v1/lease",
        Some(lease("fake")),
        "worker-secret",
    );
    assert_eq!(status, 200, "{leased}");
}

#[tokio::test(flavor = "multi_thread")]
async fn required_tags_route_work_and_explain_unschedulable_tasks() {
    let mut config = artidezi_config::parse(CONFIG).unwrap();
    config
        .projects
        .get_mut("roles")
        .unwrap()
        .required_worker_tags = vec!["docker-support".into()];
    let w = world_configured_with(
        Some(UiConfig::new(false)),
        Duration::from_secs(60),
        config,
        |_| {},
    )
    .await;
    let task = w
        .state
        .orchestrator
        .lock()
        .unwrap()
        .create_manual_task("roles", "Inspect", "admin", &Default::default())
        .unwrap();
    let lease = |tags: &[&str]| {
        let body = serde_json::json!({
            "worker_pool": "personal",
            "worker_id": "w1",
            "supported_job_schema_versions": artidezi_contract::job::SUPPORTED_JOB_SCHEMA_VERSIONS,
            "harnesses": [{"name": "fake", "version": "1.0.0"}],
            "tags": tags,
        });
        admin(
            &w.base_url,
            "POST",
            "/worker/v1/lease",
            Some(body),
            "worker-secret",
        )
        .0
    };

    assert_eq!(lease(&["rust-support"]), 204);
    let cookie = login_browser(&w.base_url);
    let (_, _, page) = browser_request(
        &w.base_url,
        &format!("/tasks/{}", task.number),
        Some(&cookie),
        None,
        None,
    );
    assert!(page.contains("No connected worker has the required tags: docker-support."));

    assert_eq!(lease(&["not a tag"]), 400);
    assert_eq!(lease(&["rust-support", "docker-support"]), 200);

    let tag = |page: &str, name: &str| {
        let end = page.find(&format!(r#"">{name}</span>"#)).unwrap();
        page[page[..end].rfind("tag-").unwrap()..end].to_owned()
    };
    let (_, _, workers) = browser_request(&w.base_url, "/workers", Some(&cookie), None, None);
    let (_, _, projects) = browser_request(&w.base_url, "/projects", Some(&cookie), None, None);
    assert_eq!(
        tag(&workers, "docker-support"),
        tag(&projects, "docker-support")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tokens_are_scoped() {
    let w = world().await;
    let base = w.base_url.clone();

    for (method, path, body) in [
        ("GET", "/admin/v1/discovery", None),
        (
            "POST",
            "/admin/v1/tasks/unknown/retry-publication",
            Some(serde_json::json!({})),
        ),
        (
            "POST",
            "/admin/v1/tasks/unknown/authorize-workflow-publication",
            Some(serde_json::json!({
                "attempt_id": "unknown",
                "attempt_record_sha256": "0".repeat(64),
                "reason": "reviewed",
                "actor": "maintainer"
            })),
        ),
        (
            "POST",
            "/admin/v1/discovery/scan",
            Some(serde_json::json!({})),
        ),
        (
            "POST",
            "/admin/v1/discovery/pr_unknown/resume",
            Some(serde_json::json!({})),
        ),
        (
            "POST",
            "/admin/v1/discovery/pr_unknown/pause",
            Some(serde_json::json!({})),
        ),
    ] {
        assert_eq!(admin(&base, method, path, body, "worker-secret").0, 403);
    }
    let (status, scan) = admin(
        &base,
        "POST",
        "/admin/v1/discovery/scan",
        Some(serde_json::json!({})),
        "admin-secret",
    );
    assert_eq!(status, 200);
    assert_eq!(scan["queued"], serde_json::json!([]));
    assert_eq!(
        admin(&base, "GET", "/admin/v1/discovery", None, "admin-secret").1,
        serde_json::json!([])
    );

    // Worker token cannot use the admin API; admin token cannot lease.
    let (status, _) = admin(
        &base,
        "POST",
        "/admin/v1/tasks",
        Some(serde_json::json!({"project": "roles", "instructions": "x"})),
        "worker-secret",
    );
    assert_eq!(status, 403);
    let (status, _) = admin(&base, "GET", "/admin/v1/tasks", None, "nope");
    assert_eq!(status, 403);
    let lease = serde_json::json!({"worker_pool": "personal", "worker_id": "w1", "supported_job_schema_versions": artidezi_contract::job::SUPPORTED_JOB_SCHEMA_VERSIONS, "harnesses": [{"name": "fake", "version": "fake-1"}]});
    let (status, _) = admin(
        &base,
        "POST",
        "/worker/v1/lease",
        Some(lease.clone()),
        "admin-secret",
    );
    assert_eq!(status, 403);
    // A wrong-token daemon fails its first call.
    let d = daemon(&w, "wrong");
    assert!(
        tokio::task::spawn_blocking(move || d.run_once())
            .await
            .unwrap()
            .is_err()
    );

    // A leased worker cannot download an artifact its job does not reference.
    let (status, _) = admin(
        &base,
        "POST",
        "/admin/v1/tasks",
        Some(serde_json::json!({"project": "roles", "instructions": "x"})),
        "admin-secret",
    );
    assert_eq!(status, 200);
    // Reject outdated workers before leasing anything, including after a controller upgrade.
    for versions in [
        serde_json::json!([1]),
        serde_json::json!([3]),
        serde_json::json!([1, 2]),
    ] {
        let mut incompatible = lease.clone();
        incompatible["supported_job_schema_versions"] = versions;
        let (status, _) = admin(
            &base,
            "POST",
            "/worker/v1/lease",
            Some(incompatible),
            "worker-secret",
        );
        assert_eq!(status, 400);
    }
    let (status, leased) = admin(
        &base,
        "POST",
        "/worker/v1/lease",
        Some(lease),
        "worker-secret",
    );
    assert_eq!(status, 200, "{leased}");
    let attempt_id = leased["attempt_id"].as_str().unwrap();
    let (status, _) = admin(
        &base,
        "GET",
        &format!(
            "/worker/v1/attempts/{attempt_id}/artifacts/{}",
            "0".repeat(64)
        ),
        None,
        "worker-secret",
    );
    assert_eq!(status, 404);
    let snapshot = leased["job"]["repositories"][0]["snapshot_bundle"]["sha256"]
        .as_str()
        .unwrap();
    let (status, _) = admin(
        &base,
        "GET",
        &format!("/worker/v1/attempts/{attempt_id}/artifacts/{snapshot}"),
        None,
        "worker-secret",
    );
    assert_eq!(status, 200);
    // Unauthenticated healthz still works.
    let (status, body) = admin(&base, "GET", "/healthz", None, "");
    assert_eq!((status, body.as_str().unwrap()), (200, "ok"));
}

fn browser_request(
    base: &str,
    path: &str,
    cookie: Option<&str>,
    origin: Option<&str>,
    form: Option<&[(&str, &str)]>,
) -> (u16, ureq::http::HeaderMap, String) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(8)))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .into();
    let mut response = if let Some(form) = form {
        let mut request = agent.post(format!("{base}{path}"));
        if let Some(cookie) = cookie {
            request = request.header("Cookie", cookie);
        }
        if let Some(origin) = origin {
            request = request.header("Origin", origin);
        }
        request.send_form(form.iter().copied()).unwrap()
    } else {
        let mut request = agent.get(format!("{base}{path}"));
        if let Some(cookie) = cookie {
            request = request.header("Cookie", cookie);
        }
        request.call().unwrap()
    };
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = response.body_mut().read_to_string().unwrap();
    (status, headers, body)
}

const UI_PASSWORD: &str = "a-separate-ui-password-for-tests";

fn test_ui_hash() -> String {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| UiConfig::hash_password(UI_PASSWORD).unwrap())
        .clone()
}

fn test_ui_user(
    id: &str,
    display_name: &str,
    instance_admin: bool,
    grants: BTreeMap<String, UiGrant>,
) -> UiUser {
    UiUser {
        id: id.into(),
        display_name: display_name.into(),
        password_hash: test_ui_hash(),
        disabled: false,
        instance_admin,
        grants,
        revision: 1,
        password_change_required: false,
        managed_by_config: false,
        timezone: "UTC".into(),
        timezone_initialized: true,
    }
}

fn login_browser(base: &str) -> String {
    let (status, headers, _) = browser_request(
        base,
        "/login",
        None,
        Some(base),
        Some(&[("username", "test-admin"), ("password", UI_PASSWORD)]),
    );
    assert_eq!(status, 303);
    headers["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

fn login_named_browser(base: &str, username: &str, password: &str) -> String {
    let (status, headers, _) = browser_request(
        base,
        "/login",
        None,
        Some(base),
        Some(&[("username", username), ("password", password)]),
    );
    assert_eq!(status, 303);
    headers["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

fn page_csrf(page: &str) -> String {
    page.split("name=\"csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn ui_is_disabled_without_explicit_configuration() {
    let w = world().await;
    for path in ["/", "/login", "/tasks", "/projects", "/assets/app.js"] {
        assert_eq!(
            browser_request(&w.base_url, path, None, None, None).0,
            404,
            "{path}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn account_timezone_is_validated_saved_and_used_without_revoking_session() {
    let w = world_with_ui(Some(UiConfig::new(false))).await;
    let cookie = login_browser(&w.base_url);
    let (_, _, account) = browser_request(&w.base_url, "/account", Some(&cookie), None, None);
    assert!(account.contains("id=\"account-timezone\""));
    assert!(account.contains("class=\"timezone-control\""));
    assert!(account.contains("id=\"browser-timezone\" type=\"button\" disabled"));
    assert!(account.contains("data-timezone=\"UTC\""));
    let csrf = page_csrf(&account);
    assert_eq!(
        browser_request(
            &w.base_url,
            "/account/timezone",
            Some(&cookie),
            Some(&w.base_url),
            Some(&[("csrf", "wrong"), ("timezone", "Asia/Tokyo")]),
        )
        .0,
        403
    );
    let (status, _, invalid) = browser_request(
        &w.base_url,
        "/account/timezone",
        Some(&cookie),
        Some(&w.base_url),
        Some(&[("csrf", &csrf), ("timezone", "Mars/Phobos")]),
    );
    assert_eq!(status, 400);
    assert!(invalid.contains("valid IANA time zone"));
    assert_eq!(
        browser_request(
            &w.base_url,
            "/account/timezone",
            Some(&cookie),
            Some(&w.base_url),
            Some(&[("csrf", &csrf), ("timezone", "Asia/Tokyo")]),
        )
        .0,
        303
    );
    let (_, _, account) = browser_request(&w.base_url, "/account", Some(&cookie), None, None);
    assert!(account.contains("data-timezone=\"Asia/Tokyo\""));
    assert!(account.contains("<option value=\"Asia/Tokyo\" selected>Asia/Tokyo</option>"));
    assert!(account.contains("data-timezone-initialized=\"true\""));
    let (status, _) = admin(
        &w.base_url,
        "POST",
        "/admin/v1/tasks",
        Some(serde_json::json!({"project": "roles", "instructions": "Check local time"})),
        "admin-secret",
    );
    assert_eq!(status, 200);
    let (_, _, tasks) = browser_request(&w.base_url, "/tasks", Some(&cookie), None, None);
    assert!(tasks.contains("data-relative-time"));
    assert!(tasks.contains("(Asia/Tokyo)"));
}

#[tokio::test(flavor = "multi_thread")]
async fn navigation_counts_follow_authenticated_pages_and_project_grants() {
    use artidezi_store::model::{TaskState, TrackedPullRequest};

    let mut config = artidezi_config::parse(CONFIG).unwrap();
    let mut hidden = config.projects["roles"].clone();
    hidden.description = "Hidden project".into();
    config.projects.insert("other".into(), hidden);
    let w = world_configured_with(
        Some(UiConfig::new(false)),
        Duration::from_secs(60),
        config,
        |_| {},
    )
    .await;
    {
        let o = w.state.orchestrator.lock().unwrap();
        for user in [
            test_ui_user("owner", "Owner", true, BTreeMap::new()),
            test_ui_user(
                "reader",
                "Reader",
                false,
                BTreeMap::from([("roles".into(), UiGrant::Read)]),
            ),
        ] {
            o.db.create_ui_user(&user).unwrap();
        }
    }
    let mut visible_number = 0;
    let mut visible_id = String::new();
    for project in ["roles", "other"] {
        let (status, task) = admin(
            &w.base_url,
            "POST",
            "/admin/v1/tasks",
            Some(serde_json::json!({"project": project, "instructions": "Count this task"})),
            "admin-secret",
        );
        assert_eq!(status, 200);
        let id = task["id"].as_str().unwrap();
        if project == "roles" {
            visible_number = task["number"].as_i64().unwrap();
            visible_id = id.to_owned();
        }
        let mut o = w.state.orchestrator.lock().unwrap();
        o.db.set_task_state(id, TaskState::NeedsHuman, "test")
            .unwrap();
        o.db.save_pull_request_source(&TrackedPullRequest {
            id: format!("pr_{project}"),
            project: project.into(),
            repository_id: "role".into(),
            forge: "fake".into(),
            remote: "org/role".into(),
            number: 1,
            url: "https://example.invalid/pull/1".into(),
            title: "Update dependency".into(),
            closed: false,
            handler_id: "updates".into(),
            observed_head: "a".repeat(40),
            head_observed_at: Timestamp::now(),
            last_task_id: None,
            runs: 1,
            paused: false,

            hold: None,
            status: "Evaluated".into(),
            follow_up: None,
            target_conflict: None,
            target_conflict_waived_head: None,
            reevaluations: Default::default(),
            queued_run_task_id: None,
        })
        .unwrap();
    }
    let event_id = {
        let o = w.state.orchestrator.lock().unwrap();
        o.db.list_events(&visible_id).unwrap()[0].id
    };
    for (username, expected) in [("owner", 2), ("reader", 1)] {
        let cookie = login_named_browser(&w.base_url, username, UI_PASSWORD);
        for path in [
            "/account".to_owned(),
            "/tasks".to_owned(),
            format!("/tasks/{visible_number}"),
            format!("/tasks/{visible_number}/events/{event_id}"),
            "/incoming-changes".to_owned(),
            "/projects".to_owned(),
            "/agent-profiles".to_owned(),
            "/workers".to_owned(),
        ] {
            let (status, _, page) = browser_request(&w.base_url, &path, Some(&cookie), None, None);
            assert_eq!(status, 200, "{username} {path}");
            for title in ["Tasks needing attention or review", "Open incoming changes"] {
                assert!(
                    page.contains(&format!("title=\"{title}\">{expected}</span>")),
                    "{username} {path}: {title}"
                );
            }
        }
        if username == "owner" {
            let (_, _, page) =
                browser_request(&w.base_url, "/tasks/new", Some(&cookie), None, None);
            assert!(page.contains("title=\"Tasks needing attention or review\">2</span>"));
            assert!(page.contains("title=\"Open incoming changes\">2</span>"));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn named_ui_users_are_project_scoped_and_readers_cannot_mutate() {
    let mut config = artidezi_config::parse(CONFIG).unwrap();
    let mut other = config.projects["roles"].clone();
    other.description = "Hidden project".into();
    other.repositories.get_mut("role").unwrap().remote = "org/other".into();
    config.projects.insert("other".into(), other);
    let password = UI_PASSWORD;
    let ui = UiConfig::new(false);
    let restart_config = config.clone();
    let w = world_configured_with(Some(ui), Duration::from_secs(60), config, |_| {}).await;
    {
        let o = w.state.orchestrator.lock().unwrap();
        for user in [
            test_ui_user("owner", "Owner", true, BTreeMap::new()),
            test_ui_user(
                "reader",
                "Reader",
                false,
                BTreeMap::from([("roles".into(), UiGrant::Read)]),
            ),
            test_ui_user(
                "writer",
                "Writer",
                false,
                BTreeMap::from([("roles".into(), UiGrant::Write)]),
            ),
        ] {
            o.db.create_ui_user(&user).unwrap();
        }
    }
    let base = &w.base_url;
    let (_, role_task) = admin(
        base,
        "POST",
        "/admin/v1/tasks",
        Some(serde_json::json!({"project":"roles","instructions":"Visible role task"})),
        "admin-secret",
    );
    let (_, other_task) = admin(
        base,
        "POST",
        "/admin/v1/tasks",
        Some(serde_json::json!({"project":"other","instructions":"Hidden project task"})),
        "admin-secret",
    );
    let role_number = role_task["number"].as_i64().unwrap();
    let other_number = other_task["number"].as_i64().unwrap();
    let reader = login_named_browser(base, "reader", password);
    let (code, _, account) = browser_request(base, "/account", Some(&reader), None, None);
    assert_eq!(code, 200);
    assert!(account.contains("Reader"));
    assert!(account.contains("roles</code>: Read"));
    assert!(account.contains("title=\"Tasks needing attention or review\""));
    assert!(account.contains("title=\"Open incoming changes\""));
    let (code, _, page) = browser_request(base, "/tasks", Some(&reader), None, None);
    assert_eq!(code, 200);
    assert!(page.contains("Visible role task"));
    assert!(!page.contains("Hidden project task"));
    assert!(!page.contains("New task"));
    let (_, _, projects) = browser_request(base, "/projects", Some(&reader), None, None);
    assert!(projects.contains("A role."));
    assert!(!projects.contains("Hidden project"));
    let csrf = page_csrf(&page);
    let (_, _, detail) = browser_request(
        base,
        &format!("/tasks/{role_number}"),
        Some(&reader),
        None,
        None,
    );
    assert!(!detail.contains("Request a revision"));
    assert!(!detail.contains("Close task"));
    for path in [
        format!("/tasks/{other_number}"),
        format!("/tasks/{other_number}/events/1"),
        format!("/tasks/{other_number}/attempts/unknown/logs/unknown"),
    ] {
        assert_eq!(
            browser_request(base, &path, Some(&reader), None, None).0,
            404
        );
    }
    let hidden = browser_request(
        base,
        &format!("/tasks/{other_number}"),
        Some(&reader),
        None,
        None,
    )
    .2;
    let missing = browser_request(base, "/tasks/999999", Some(&reader), None, None).2;
    assert_eq!(hidden, missing);
    assert_eq!(
        browser_request(base, "/workers", Some(&reader), None, None).0,
        200
    );
    assert_eq!(
        browser_request(base, "/tasks/new", Some(&reader), None, None).0,
        403
    );
    assert_eq!(
        browser_request(
            base,
            "/tasks",
            Some(&reader),
            Some(base),
            Some(&[
                ("csrf", &csrf),
                ("project", "roles"),
                ("instructions", "No")
            ])
        )
        .0,
        403
    );
    assert_eq!(
        browser_request(
            base,
            &format!("/tasks/{role_number}/close"),
            Some(&reader),
            Some(base),
            Some(&[("csrf", &csrf)])
        )
        .0,
        403
    );
    let writer = login_named_browser(base, "writer", password);
    let csrf = page_csrf(&browser_request(base, "/tasks", Some(&writer), None, None).2);
    assert_eq!(
        browser_request(
            base,
            "/tasks",
            Some(&writer),
            Some(base),
            Some(&[
                ("csrf", &csrf),
                ("project", "other"),
                ("instructions", "No")
            ])
        )
        .0,
        403
    );
    assert_eq!(
        browser_request(
            base,
            "/incoming-changes/scan",
            Some(&writer),
            Some(base),
            Some(&[("csrf", &csrf)])
        )
        .0,
        403
    );
    let (code, headers, _) = browser_request(
        base,
        "/tasks",
        Some(&writer),
        Some(base),
        Some(&[
            ("csrf", &csrf),
            ("project", "roles"),
            ("instructions", "Writer created task"),
        ]),
    );
    assert_eq!(code, 303);
    let number = headers["location"]
        .to_str()
        .unwrap()
        .split('/')
        .nth(2)
        .unwrap()
        .split('?')
        .next()
        .unwrap();
    let (_, all_tasks) = admin(base, "GET", "/admin/v1/tasks", None, "admin-secret");
    let created = all_tasks
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["number"].as_i64() == number.parse().ok())
        .unwrap();
    assert_eq!(created["created_by"], "user:writer (Writer)");
    let owner = login_named_browser(base, "owner", password);
    assert_eq!(
        browser_request(base, "/workers", Some(&owner), None, None).0,
        200
    );
    assert_eq!(
        browser_request(
            base,
            &format!("/tasks/{other_number}"),
            Some(&owner),
            None,
            None
        )
        .0,
        200
    );
    {
        let mut o = w.state.orchestrator.lock().unwrap();
        let mut writer_user = o.db.get_ui_user("writer").unwrap().unwrap();
        writer_user.grants.insert("roles".into(), UiGrant::Read);
        assert!(o.db.update_ui_user(&writer_user).unwrap());
    }
    assert_eq!(
        browser_request(base, "/tasks", Some(&writer), None, None).0,
        200
    );
    assert_eq!(
        browser_request(
            base,
            "/tasks",
            Some(&writer),
            Some(base),
            Some(&[
                ("csrf", &csrf),
                ("project", "roles"),
                ("instructions", "No longer a writer"),
            ])
        )
        .0,
        403
    );
    {
        let mut o = w.state.orchestrator.lock().unwrap();
        let mut reader_user = o.db.get_ui_user("reader").unwrap().unwrap();
        reader_user.disabled = true;
        assert!(o.db.update_ui_user(&reader_user).unwrap());
    }
    assert_eq!(
        browser_request(base, "/tasks", Some(&reader), None, None).0,
        303
    );
    let restarted = reopen_with_ui(&w, restart_config, UiConfig::new(false)).await;
    assert_eq!(
        browser_request(&restarted, "/tasks", Some(&reader), None, None).0,
        303
    );
    assert_eq!(
        browser_request(
            &restarted,
            "/login",
            None,
            Some(&restarted),
            Some(&[("username", "reader"), ("password", password)])
        )
        .0,
        401
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ui_assets_are_content_addressed_without_caching_private_pages_or_errors() {
    use sha2::{Digest, Sha256};

    let w = world_with_ui(Some(UiConfig::new(false))).await;
    let base = &w.base_url;
    let (_, headers, login) = browser_request(base, "/login", None, None, None);
    assert_eq!(headers["cache-control"], "no-store");
    for (attribute, extension, content_type) in [
        ("href", "css", "text/css; charset=utf-8"),
        ("src", "js", "text/javascript; charset=utf-8"),
        ("href", "svg", "image/svg+xml"),
    ] {
        let path = login
            .split(&format!("{attribute}=\"/assets/"))
            .skip(1)
            .filter_map(|part| part.split('"').next())
            .find(|path| path.ends_with(&format!(".{extension}")))
            .unwrap();
        let path = format!("/assets/{path}");
        if extension == "svg" {
            assert!(login.contains(&format!(
                r#"<link rel="icon" type="image/svg+xml" href="{path}">"#
            )));
            assert!(login.contains(&format!(r#"<img class="brand-mark" src="{path}""#)));
        }
        let (code, headers, body) = browser_request(base, &path, None, None, None);
        assert_eq!(code, 200);
        assert_eq!(headers["content-type"], content_type);
        assert_eq!(
            headers["cache-control"],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(headers["x-content-type-options"], "nosniff");
        let hash = hex::encode(Sha256::digest(body.as_bytes()));
        assert_eq!(path, format!("/assets/app.{hash}.{extension}"));
        let (code, headers, unversioned) =
            browser_request(base, &format!("/assets/app.{extension}"), None, None, None);
        assert_eq!(code, 200);
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(body, unversioned);
        let old_hash = if hash.starts_with('0') { "1" } else { "0" }.repeat(64);
        let (code, headers, _) = browser_request(
            base,
            &format!("/assets/app.{old_hash}.{extension}"),
            None,
            None,
            None,
        );
        assert_eq!(code, 307);
        assert_eq!(headers["location"], path);
        assert_eq!(headers["cache-control"], "no-store");
        let (code, headers, _) = browser_request(base, &path, None, None, Some(&[]));
        assert_eq!(code, 405);
        assert_eq!(headers["cache-control"], "no-store");
    }
    let cookie = login_browser(base);
    for (path, code) in [
        ("/tasks", 200),
        ("/tasks/999999", 404),
        ("/assets/app.invalid.css", 404),
        ("/assets/missing.js", 404),
    ] {
        let (actual, headers, _) = browser_request(base, path, Some(&cookie), None, None);
        assert_eq!(actual, code, "{path}");
        assert_eq!(headers["cache-control"], "no-store", "{path}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ui_long_instructions_keep_complete_safe_markdown_without_javascript() {
    let w = world_with_ui(Some(UiConfig::new(false))).await;
    let instructions = format!(
        "# Requested work\n\n{}\n**Final requirement** <script>unsafe()</script>",
        "- Preserve the public interface.\n".repeat(30)
    );
    let task = w
        .state
        .orchestrator
        .lock()
        .unwrap()
        .create_manual_task(
            "roles",
            &instructions,
            "admin",
            &artidezi_config::resolve::TaskSelection::default(),
        )
        .unwrap();
    let cookie = login_browser(&w.base_url);
    let (_, headers, page) = browser_request(
        &w.base_url,
        &format!("/tasks/{}", task.number),
        Some(&cookie),
        None,
        None,
    );
    assert_eq!(headers["cache-control"], "no-store");
    assert!(page.contains(r#"id="instructions-preview" hidden>"#));
    let content = page.split(r#"id="instructions-content">"#).nth(1).unwrap();
    assert!(content.contains("<strong>Final requirement</strong>"));
    assert!(content.contains("&lt;script&gt;unsafe()&lt;/script&gt;"));
    assert!(!page.contains("<script>unsafe()"));
    assert!(page.contains(r#"aria-controls="instructions-content instructions-preview" aria-expanded="true" hidden>Show less</button>"#));
    assert!(!page.contains(&format!(r#"href="/tasks/{}/instructions""#, task.number)));
}

#[tokio::test(flavor = "multi_thread")]
async fn browser_authentication_is_separate_and_csrf_protected() {
    let w = world_with_ui(Some(UiConfig::new(false))).await;
    let base = &w.base_url;
    for path in [
        "/attention",
        "/tasks",
        "/tasks/new",
        "/projects",
        "/tasks/anything",
        "/tasks/anything/instructions",
        "/tasks/anything/events/1",
        "/incoming-changes",
        "/tasks/x/attempts/y/logs/z",
        "/tasks/x/attempts/y/patches/z",
    ] {
        let (code, headers, body) = browser_request(base, path, None, None, None);
        assert_eq!(code, 303, "{path}: {body}");
        assert_eq!(headers["location"], "/login");
        assert_eq!(headers["cache-control"], "no-store");
    }
    // Login CSRF is rejected before checking a correct password.
    assert_eq!(
        browser_request(
            base,
            "/login",
            None,
            None,
            Some(&[("username", "test-admin"), ("password", UI_PASSWORD)])
        )
        .0,
        403
    );
    assert_eq!(
        browser_request(
            base,
            "/login",
            None,
            Some("https://other.invalid"),
            Some(&[("username", "test-admin"), ("password", UI_PASSWORD)])
        )
        .0,
        403
    );
    for wrong in ["wrong", "admin-secret", "worker-secret"] {
        let (code, _, body) = browser_request(
            base,
            "/login",
            None,
            Some(base),
            Some(&[("password", wrong)]),
        );
        assert_eq!(code, 401);
        assert!(!body.contains(UI_PASSWORD));
    }
    let cookie = login_browser(base);
    assert!(!cookie.contains(UI_PASSWORD));
    assert_eq!(
        browser_request(base, "/admin/users", Some(&cookie), None, None).0,
        404
    );
    let (code, headers, body) = browser_request(base, "/tasks", Some(&cookie), None, None);
    assert_eq!(code, 200);
    // no-referrer makes Chromium send Origin: null on a form POST, breaking login/CSRF.
    assert_eq!(headers["referrer-policy"], "same-origin");
    assert!(
        headers["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'")
    );
    assert!(!body.contains("admin-secret"));
    let csrf = page_csrf(&body);
    // A browser session cannot authorize the token-only admin or worker APIs.
    assert_eq!(
        browser_request(base, "/admin/v1/tasks", Some(&cookie), None, None).0,
        403
    );
    assert_eq!(
        browser_request(
            base,
            "/tasks",
            Some(&cookie),
            Some(base),
            Some(&[
                ("csrf", "wrong"),
                ("project", "roles"),
                ("instructions", "x")
            ])
        )
        .0,
        403
    );
    assert_eq!(
        browser_request(
            base,
            "/tasks",
            Some(&cookie),
            Some("https://other.invalid"),
            Some(&[("csrf", &csrf), ("project", "roles"), ("instructions", "x")])
        )
        .0,
        403
    );
    assert_eq!(
        browser_request(
            base,
            "/logout",
            Some(&cookie),
            Some(base),
            Some(&[("csrf", &csrf)])
        )
        .0,
        303
    );
    assert_eq!(
        browser_request(base, "/tasks", Some(&cookie), None, None).0,
        303
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ui_uses_secure_cookies_and_throttles_bad_passwords() {
    let w = world_with_ui(Some(UiConfig::new(true))).await;
    let secure_origin = w.base_url.replace("http://", "https://");
    assert_eq!(
        browser_request(
            &w.base_url,
            "/login",
            None,
            Some(&w.base_url),
            Some(&[("username", "test-admin"), ("password", UI_PASSWORD)])
        )
        .0,
        403
    );
    let (code, headers, _) = browser_request(
        &w.base_url,
        "/login",
        None,
        Some(&secure_origin),
        Some(&[("username", "test-admin"), ("password", UI_PASSWORD)]),
    );
    assert_eq!(code, 303);
    let cookie = headers["set-cookie"].to_str().unwrap();
    for property in [
        "__Host-artidezi_session=",
        "HttpOnly",
        "SameSite=Strict",
        "Secure",
        "Path=/",
        "Max-Age=2592000",
    ] {
        assert!(cookie.contains(property));
    }
    for _ in 0..20 {
        assert_eq!(
            browser_request(
                &w.base_url,
                "/login",
                None,
                Some(&secure_origin),
                Some(&[("password", "bad")])
            )
            .0,
            401
        );
    }
    assert_eq!(
        browser_request(
            &w.base_url,
            "/login",
            None,
            Some(&secure_origin),
            Some(&[("password", "bad")])
        )
        .0,
        429
    );
    assert_eq!(
        browser_request(
            &w.base_url,
            "/login",
            None,
            Some(&secure_origin),
            Some(&[("username", "other"), ("password", "bad")])
        )
        .0,
        401
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ui_sessions_survive_restart_with_csrf_and_honor_revocation() {
    async fn reopen(w: &World) -> String {
        let mut forges: BTreeMap<String, Box<dyn ForgeAdapter>> = BTreeMap::new();
        forges.insert("fake".into(), Box::new(w.forge.clone()));
        let config = artidezi_config::parse(CONFIG).unwrap();
        // Reopen durable state with a fresh HTTP/router state, without copying any sessions.
        let state = Arc::new(AppState::new(
            Orchestrator::open(config, &w.root.join("data"), forges).unwrap(),
            Tokens {
                workers: Vec::new(),
                admin: "admin-secret".into(),
            },
            Duration::from_secs(60),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = router_with_ui(state, Some(UiConfig::new(false)));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }
    let w = world_with_ui(Some(UiConfig::new(false))).await;
    {
        let mut o = w.state.orchestrator.lock().unwrap();
        let mut user = o.db.get_ui_user("test-admin").unwrap().unwrap();
        user.password_change_required = true;
        assert!(o.db.update_ui_user(&user).unwrap());
    }
    let cookie = login_browser(&w.base_url);
    let page = browser_request(&w.base_url, "/tasks", Some(&cookie), None, None).2;
    assert!(page.contains("password-notice"));
    let csrf = page_csrf(&page);
    let restarted = reopen(&w).await;
    let (code, _, page) = browser_request(&restarted, "/tasks", Some(&cookie), None, None);
    assert_eq!(code, 200);
    assert_eq!(
        page_csrf(&page),
        csrf,
        "Existing forms still work after restart"
    );
    let tampered = format!("{}x", cookie);
    assert_eq!(
        browser_request(&restarted, "/tasks", Some(&tampered), None, None).0,
        303
    );
    assert_eq!(
        browser_request(
            &restarted,
            "/logout",
            Some(&cookie),
            Some(&restarted),
            Some(&[("csrf", &csrf)])
        )
        .0,
        303
    );
    let restarted = reopen(&w).await;
    assert_eq!(
        browser_request(&restarted, "/tasks", Some(&cookie), None, None).0,
        303,
        "Logout persists"
    );

    let cookie = login_browser(&restarted);
    let other_cookie = login_browser(&restarted);
    let csrf = page_csrf(&browser_request(&restarted, "/account", Some(&cookie), None, None).2);
    let new_password = "another-long-random-ui-test-password";
    let (code, _, failed_password_page) = browser_request(
        &restarted,
        "/account/password",
        Some(&cookie),
        Some(&restarted),
        Some(&[
            ("csrf", &csrf),
            ("current_password", "wrong"),
            ("new_password", new_password),
            ("confirm_password", new_password),
        ]),
    );
    assert_eq!(code, 401);
    assert!(failed_password_page.contains("title=\"Tasks needing attention or review\""));
    assert!(failed_password_page.contains("title=\"Open incoming changes\""));
    assert_eq!(
        browser_request(
            &restarted,
            "/account/password",
            Some(&cookie),
            Some(&restarted),
            Some(&[
                ("csrf", &csrf),
                ("current_password", UI_PASSWORD),
                ("new_password", new_password),
                ("confirm_password", "different"),
            ])
        )
        .0,
        400
    );
    assert_eq!(
        browser_request(
            &restarted,
            "/account/password",
            Some(&cookie),
            Some(&restarted),
            Some(&[
                ("csrf", &csrf),
                ("current_password", UI_PASSWORD),
                ("new_password", new_password),
                ("confirm_password", new_password),
            ])
        )
        .0,
        303
    );
    let rotated = reopen(&w).await;
    assert_eq!(
        browser_request(&rotated, "/tasks", Some(&cookie), None, None).0,
        303,
        "Password rotation revokes old sessions"
    );
    assert_eq!(
        browser_request(&rotated, "/tasks", Some(&other_cookie), None, None).0,
        303
    );
    assert_eq!(
        browser_request(
            &rotated,
            "/login",
            None,
            Some(&rotated),
            Some(&[("username", "test-admin"), ("password", UI_PASSWORD)])
        )
        .0,
        401
    );
    let (code, _, _) = browser_request(
        &rotated,
        "/login",
        None,
        Some(&rotated),
        Some(&[("username", "test-admin"), ("password", new_password)]),
    );
    assert_eq!(code, 303);
    let fresh_cookie = login_named_browser(&rotated, "test-admin", new_password);
    assert!(
        !browser_request(&rotated, "/tasks", Some(&fresh_cookie), None, None)
            .2
            .contains("password-notice")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ui_creates_revises_and_closes_tasks_and_escapes_untrusted_text() {
    let w = world_with_ui(Some(UiConfig::new(false))).await;
    let base = &w.base_url;
    let cookie = login_browser(base);
    let (_, _, page) = browser_request(base, "/tasks/new", Some(&cookie), None, None);
    let csrf = page_csrf(&page);
    let instructions = "Fix <script>alert('unsafe')</script> & **document the result**";
    for (field, bad) in [
        ("project", "unknown"),
        ("agent_profile", "unknown"),
        ("delivery_mode", "direct_push_fast_forward"),
    ] {
        let mut fields = vec![
            ("csrf", csrf.as_str()),
            ("project", "roles"),
            ("instructions", instructions),
        ];
        fields.retain(|(key, _)| *key != field);
        fields.push((field, bad));
        let (code, _, page) =
            browser_request(base, "/tasks", Some(&cookie), Some(base), Some(&fields));
        assert_eq!(code, 400, "{page}");
        assert!(page.contains("&lt;script&gt;"));
        assert!(!page.contains("<script>alert"));
    }
    let (code, headers, _) = browser_request(
        base,
        "/tasks",
        Some(&cookie),
        Some(base),
        Some(&[
            ("csrf", &csrf),
            ("project", "roles"),
            ("instructions", instructions),
        ]),
    );
    assert_eq!(code, 303);
    let path = headers["location"]
        .to_str()
        .unwrap()
        .split('?')
        .next()
        .unwrap()
        .to_owned();
    let number: i64 = path.strip_prefix("/tasks/").unwrap().parse().unwrap();
    let id = w
        .state
        .orchestrator
        .lock()
        .unwrap()
        .db
        .get_task_by_number(number)
        .unwrap()
        .id;
    let d = daemon(&w, "worker-secret");
    assert!(
        tokio::task::spawn_blocking(move || d.run_once())
            .await
            .unwrap()
            .unwrap()
    );
    let (code, _, page) = browser_request(base, &path, Some(&cookie), None, None);
    assert_eq!(code, 200);
    assert!(page.contains("Ready for review"));
    assert!(page.contains("Recorded a change over HTTP."));
    assert!(page.contains("<strong>document the result</strong>"));
    assert!(page.contains("&lt;script&gt;"));
    assert!(!page.contains("<script>alert"));
    // Both evidence views are restricted to verified text artifacts of this task/attempt.
    let (attempt_id, patch_sha, log_sha, raw_patch, unrelated_task) = {
        let mut o = w.state.orchestrator.lock().unwrap();
        let mut other = o.db.get_task(&id).unwrap();
        other.id = "tsk_unrelated_patch_test".into();
        o.db.insert_task(&other).unwrap();
        let attempt = o.db.list_attempts(&id).unwrap().remove(0);
        let record: artidezi_contract::attempt::AttemptRecord = o
            .artifacts
            .get_json(attempt.attempt_record.as_ref().unwrap())
            .unwrap();
        let patch = record
            .artifacts
            .iter()
            .find(|a| a.name.ends_with(".patch"))
            .unwrap();
        let log = record
            .artifacts
            .iter()
            .find(|a| a.name.ends_with("stdout.log"))
            .unwrap();
        let raw = o
            .artifacts
            .get(&artidezi_contract::common::ArtifactRef {
                sha256: patch.sha256.clone(),
                size: patch.size,
            })
            .unwrap();
        (
            attempt.id,
            patch.sha256.clone(),
            log.sha256.clone(),
            raw,
            other.id,
        )
    };
    let patch_path = format!("{path}/attempts/{attempt_id}/patches/{patch_sha}");
    assert!(page.contains(&patch_path));
    let (code, headers, preview) = browser_request(base, &patch_path, Some(&cookie), None, None);
    assert_eq!(code, 200);
    assert_eq!(headers["content-type"], "text/html; charset=utf-8");
    assert!(preview.contains("diff-added"));
    assert!(preview.contains("CHANGES.md</h2>"));
    assert!(preview.contains(&format!("?attempt=1#attempt-{attempt_id}")));
    assert!(preview.contains("Attempt #1</a>"));
    assert!(preview.contains("/tasks?project=roles"));
    assert!(!preview.contains("Back to attempt"));
    let raw_path = format!("{path}/attempts/{attempt_id}/logs/{patch_sha}");
    assert!(preview.contains(&raw_path));
    let (code, headers, raw) = browser_request(base, &raw_path, Some(&cookie), None, None);
    assert_eq!(code, 200);
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    assert_eq!(raw.as_bytes(), raw_patch);
    for invalid in [
        format!("{path}/attempts/{attempt_id}/patches/{log_sha}"),
        format!("{path}/attempts/{attempt_id}/patches/{}", "0".repeat(64)),
        format!("{path}/attempts/unrelated/patches/{patch_sha}"),
        format!("/tasks/{unrelated_task}/attempts/{attempt_id}/patches/{patch_sha}"),
    ] {
        assert_eq!(
            browser_request(base, &invalid, Some(&cookie), None, None).0,
            404
        );
    }
    assert_eq!(
        browser_request(
            base,
            &format!("{path}/revisions"),
            Some(&cookie),
            Some(base),
            Some(&[("csrf", &csrf), ("feedback", "Please revise the note")])
        )
        .0,
        303
    );
    // A second request races with the queued revision. Preserve the user's draft
    // and escape it in the error response instead of losing it on a generic page.
    let (code, _, page) = browser_request(
        base,
        &format!("{path}/revisions"),
        Some(&cookie),
        Some(base),
        Some(&[
            ("csrf", &csrf),
            ("feedback", "Keep <script>this draft</script>"),
        ]),
    );
    assert!((400..500).contains(&code), "{page}");
    assert!(page.contains("Keep &lt;script&gt;this draft&lt;/script&gt;"));
    assert!(!page.contains("<script>this draft"));
    let d = daemon(&w, "worker-secret");
    assert!(
        tokio::task::spawn_blocking(move || d.run_once())
            .await
            .unwrap()
            .unwrap()
    );
    let (_, _, page) = browser_request(base, &path, Some(&cookie), None, None);
    assert!(page.contains("Attempt 2"));
    assert!(page.contains("Please revise the note"));
    assert!(!page.contains("<details"));
    assert_eq!(page.matches("class=\"panel attempt\"").count(), 1);
    let (_, _, previous) = browser_request(
        base,
        &format!("{path}?attempt=1"),
        Some(&cookie),
        None,
        None,
    );
    assert!(previous.contains("Attempt 1</h2>"));
    assert!(!previous.contains("id=\"feedback\""));
    // Tabs list the newest attempt first and mark the selected one.
    let tabs = previous
        .split("<nav class=\"attempt-tabs\"")
        .nth(1)
        .unwrap()
        .split("</nav>")
        .next()
        .unwrap();
    assert!(tabs.find("?attempt=2#results").unwrap() < tabs.find("?attempt=1#results").unwrap());
    assert_eq!(tabs.matches("aria-current=\"page\"").count(), 1);
    let selected = tabs.split("?attempt=1#results").nth(1).unwrap();
    assert!(selected.split('>').next().unwrap().contains("aria-current"));
    // The tabs replace the visible heading, which screen readers still find.
    assert!(previous.contains(r#"<h2 class="visually-hidden">Attempt 1</h2>"#));
    assert_eq!(
        browser_request(
            base,
            &format!("{path}?attempt=9999"),
            Some(&cookie),
            None,
            None
        )
        .0,
        404
    );
    let (code, headers, _) = browser_request(
        base,
        &format!("{path}/instructions"),
        Some(&cookie),
        None,
        None,
    );
    assert_eq!(code, 303);
    assert_eq!(headers["location"], format!("{path}#instructions-content"));
    let (_, _, full) = browser_request(base, &path, Some(&cookie), None, None);
    assert!(full.contains("&lt;script&gt;"));
    assert!(full.contains("<strong>document the result</strong>"));
    assert!(!full.contains("<script>alert"));
    let event_id = w
        .state
        .orchestrator
        .lock()
        .unwrap()
        .db
        .list_events(&id)
        .unwrap()[0]
        .id;
    let (code, _, event) = browser_request(
        base,
        &format!("{path}/events/{event_id}"),
        Some(&cookie),
        None,
        None,
    );
    assert_eq!(code, 200);
    assert!(event.contains("event-payload"));
    assert_eq!(
        browser_request(
            base,
            &format!("{path}/events/999999"),
            Some(&cookie),
            None,
            None
        )
        .0,
        404
    );

    let task = w
        .state
        .orchestrator
        .lock()
        .unwrap()
        .db
        .get_task(&id)
        .unwrap();
    assert_eq!(task.created_by, "user:test-admin (Test admin)");
    // Without JavaScript the first POST is a confirmation page, not a mutation.
    let (status, _, confirmation) = browser_request(
        base,
        &format!("{path}/close"),
        Some(&cookie),
        Some(base),
        Some(&[("csrf", &csrf)]),
    );
    assert_eq!(status, 200);
    assert!(confirmation.contains("Close this task?"));
    assert_eq!(
        w.state
            .orchestrator
            .lock()
            .unwrap()
            .db
            .get_task(&id)
            .unwrap()
            .state,
        task.state
    );
    assert_eq!(
        browser_request(
            base,
            &format!("{path}/close"),
            Some(&cookie),
            Some(base),
            Some(&[("csrf", &csrf), ("confirmed", "true")])
        )
        .0,
        303
    );
    let (_, _, page) = browser_request(base, &path, Some(&cookie), None, None);
    assert!(page.contains(r#"class="status closed""#));
    assert!(!page.contains("id=\"feedback\""));
}

#[tokio::test(flavor = "multi_thread")]
async fn ui_search_handles_many_projects_and_escaped_queries_without_javascript() {
    let w = world_with_setup(Some(UiConfig::new(false)), |o| {
        let template = o.config.projects["roles"].clone();
        for number in 0..40 {
            let mut project = template.clone();
            project.description = format!("Maintenance for component {number}");
            project.repositories.get_mut("role").unwrap().remote =
                format!("org/library-{number:02}");
            o.config
                .projects
                .insert(format!("application-{number:02}"), project);
        }
    })
    .await;
    let cookie = login_browser(&w.base_url);
    for (query, expected) in [
        ("", 41),
        ("?q=APPLICATION-17", 1),
        ("?q=org%2Flibrary-17", 1),
        ("?q=not-a-project", 0),
    ] {
        let (code, _, body) = browser_request(
            &w.base_url,
            &format!("/projects{query}"),
            Some(&cookie),
            None,
            None,
        );
        assert_eq!(code, 200);
        assert_eq!(
            body.matches("class=\"panel project-card\"").count(),
            expected
        );
        assert!(body.contains(&format!("{expected} of 41 projects")));
    }
    for path in [
        "/projects?q=%3Cscript%3Ealert%281%29%3C%2Fscript%3E",
        "/tasks?q=%3Cscript%3Ealert%281%29%3C%2Fscript%3E&filter=review",
    ] {
        let (code, _, body) = browser_request(&w.base_url, path, Some(&cookie), None, None);
        assert_eq!(code, 200);
        assert!(body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(!body.contains("<script>alert"));
    }
    let (code, _, workers) = browser_request(&w.base_url, "/workers", Some(&cookie), None, None);
    assert_eq!(code, 200);
    assert!(workers.contains("Configured worker pools"));
    assert!(workers.contains("Worker pool"));
}

#[tokio::test(flavor = "multi_thread")]
async fn ui_project_filters_paginate_and_task_numbers_keep_old_links() {
    let w = world_with_setup(Some(UiConfig::new(false)), |o| {
        let definition = o.config.projects["roles"].clone();
        o.config.projects.insert("roles-extra".into(), definition);
        let original = o
            .create_manual_task(
                "roles",
                "needle: first task",
                "admin",
                &artidezi_config::resolve::TaskSelection::default(),
            )
            .unwrap();
        o.db.set_task_state(
            &original.id,
            artidezi_store::model::TaskState::AwaitingReview,
            "test",
        )
        .unwrap();
        for index in 1..57 {
            let mut task = original.clone();
            task.id = artidezi_store::new_id("tsk");
            task.number = 0;
            task.instructions = format!("needle: task {index}");
            task.state = artidezi_store::model::TaskState::AwaitingReview;
            if index == 55 {
                task.state = artidezi_store::model::TaskState::NeedsHuman;
            }
            if index == 56 {
                task.project = "roles-extra".into();
                task.instructions = "Unrelated project task".into();
            }
            o.db.insert_task(&task).unwrap();
        }
    })
    .await;
    let original = w
        .state
        .orchestrator
        .lock()
        .unwrap()
        .db
        .get_task_by_number(1)
        .unwrap();
    let cookie = login_browser(&w.base_url);
    for (page, count) in [(1, 50), (2, 5)] {
        let (code, _, body) = browser_request(
            &w.base_url,
            &format!("/tasks?project=roles&filter=review&q=needle&page={page}"),
            Some(&cookie),
            None,
            None,
        );
        assert_eq!(code, 200);
        assert_eq!(body.matches("class=\"task-row row-tone-").count(), count);
        assert!(body.contains(&format!("Page {page} of 2 · 55 tasks")));
        assert!(body.contains("project=roles&amp;filter=review&amp;q=needle&amp;page="));
        assert!(body.contains(r#"<option value="roles" selected>roles</option>"#));
        assert!(body.contains(r#"class="task-project" href="/tasks?project=roles""#));
        assert!(!body.contains("Unrelated project task"));
    }
    let (_, _, attention) = browser_request(
        &w.base_url,
        "/tasks?project=roles&filter=attention&q=needle",
        Some(&cookie),
        None,
        None,
    );
    assert_eq!(attention.matches("class=\"task-row row-tone-").count(), 1);
    let (_, _, projects) = browser_request(&w.base_url, "/projects", Some(&cookie), None, None);
    assert!(projects.contains(r#"href="/tasks?project=roles""#));
    assert!(projects.contains("56 tasks</a>"));
    let (_, _, old) = browser_request(
        &w.base_url,
        &format!("/tasks/{}", original.id),
        Some(&cookie),
        None,
        None,
    );
    let (code, _, numeric) = browser_request(
        &w.base_url,
        &format!("/tasks/{}", original.number),
        Some(&cookie),
        None,
        None,
    );
    assert_eq!(code, 200);
    assert_eq!(old, numeric);
    assert!(numeric.contains(&format!(
        r#"aria-current="page">Task #{}</span>"#,
        original.number
    )));
    assert!(numeric.contains(&format!("/tasks/{}/revisions", original.id)));
    assert_eq!(
        browser_request(&w.base_url, "/tasks/99999", Some(&cookie), None, None).0,
        404
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ui_distinguishes_automatic_ci_waiting_from_worker_activity_and_human_holds() {
    let w = world_with_setup(Some(UiConfig::new(false)), |o| {
        let original = o
            .create_manual_task(
                "roles",
                "Ordinary worker task",
                "admin",
                &artidezi_config::resolve::TaskSelection::default(),
            )
            .unwrap();
        let mut task = original.clone();
        task.id = artidezi_store::new_id("tsk");
        task.number = 0;
        task.kind = artidezi_store::model::TaskKind::PullRequest;
        task.instructions = "An accepted update waiting for checks".into();
        o.db.insert_task(&task).unwrap();
        o.db.wait_for_source_ci(&task.id, Timestamp::now() + SignedDuration::from_mins(10))
            .unwrap();
    })
    .await;
    let cookie = login_browser(&w.base_url);
    let (code, _, page) = browser_request(
        &w.base_url,
        "/tasks?project=roles&filter=waiting",
        Some(&cookie),
        None,
        None,
    );
    assert_eq!(code, 200);
    assert_eq!(page.matches("class=\"task-row row-tone-").count(), 1);
    assert!(page.contains("An accepted update waiting for checks"));
    assert!(!page.contains("Ordinary worker task"));
    assert!(page.contains("status waiting_for_ci"));
    let (code, _, page) = browser_request(&w.base_url, "/tasks/2", Some(&cookie), None, None);
    assert_eq!(code, 200);
    assert!(page.contains("Waiting for CI"));
    assert!(page.contains("Delivery continues automatically"));
    assert!(!page.contains("Retry publication"));
    assert!(!page.contains("Evaluate again"));
    assert!(page.contains("Close task"));
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_delivery_retries_show_their_schedule_without_asking_for_attention() {
    let w = world_with_setup(Some(UiConfig::new(false)), |o| {
        use artidezi_store::model::{EvaluationRetry, Hold, HoldReason, TaskHold, TaskState};
        let failed = o
            .create_manual_task(
                "roles",
                "Evaluate me",
                "admin",
                &artidezi_config::resolve::TaskSelection::default(),
            )
            .unwrap();
        let attempt = o.db.latest_attempt(&failed.id).unwrap().unwrap();
        let mut hold = Hold::new(HoldReason::FailedRun, "The worker did not finish");
        hold.retry = Some(EvaluationRetry::Failed);
        hold.retries = 1;
        hold.max_retries = 1;
        hold.next_at = Some(Timestamp::now() + SignedDuration::from_mins(40));
        o.db.hold_task(
            TaskHold {
                task_id: &failed.id,
                attempt_id: &attempt.id,
                state: TaskState::WaitingToRetry,
                event: "evaluation.retry_scheduled",
                payload: serde_json::json!({"retry": 1, "max_retries": 1}),
                source: None,
                hold: Some(&hold),
            },
            "orchestrator",
        )
        .unwrap();
        let postponed = o
            .create_manual_task(
                "roles",
                "Postpone me",
                "admin",
                &artidezi_config::resolve::TaskSelection::default(),
            )
            .unwrap();
        let attempt = o.db.latest_attempt(&postponed.id).unwrap().unwrap();
        let mut hold = Hold::new(HoldReason::TemporaryBlocker, "No image <yet>");
        hold.retry = Some(EvaluationRetry::RetryLater);
        hold.retries = 2;
        hold.max_retries = 4;
        hold.next_at = Some(Timestamp::now() + SignedDuration::from_mins(170));
        o.db.hold_task(
            TaskHold {
                task_id: &postponed.id,
                attempt_id: &attempt.id,
                state: TaskState::WaitingToRetry,
                event: "evaluation.retry_scheduled",
                payload: serde_json::json!({"kind": "retry_later", "retry": 2, "max_retries": 4}),
                source: None,
                hold: Some(&hold),
            },
            "orchestrator",
        )
        .unwrap();
        let task = o
            .create_manual_task(
                "roles",
                "Deliver me",
                "admin",
                &artidezi_config::resolve::TaskSelection::default(),
            )
            .unwrap();
        let attempt = o.db.latest_attempt(&task.id).unwrap().unwrap();
        let mut hold = Hold::new(HoldReason::Delivery, "GitHub HTTP 503 <script>");
        hold.retries = 2;
        hold.max_retries = 8;
        hold.next_at = Some(Timestamp::now() + SignedDuration::from_mins(4));
        o.db.hold_task(
            TaskHold {
                task_id: &task.id,
                attempt_id: &attempt.id,
                state: TaskState::WaitingToRetry,
                event: "delivery.retry_scheduled",
                payload: serde_json::json!({"retry": 2, "max_retries": 8}),
                source: None,
                hold: Some(&hold),
            },
            "orchestrator",
        )
        .unwrap();
    })
    .await;
    let cookie = login_browser(&w.base_url);
    let (code, _, page) = browser_request(
        &w.base_url,
        "/tasks?filter=waiting",
        Some(&cookie),
        None,
        None,
    );
    assert_eq!(code, 200);
    assert!(page.contains("status waiting_to_retry"));
    let (_, _, page) = browser_request(
        &w.base_url,
        "/tasks?filter=attention",
        Some(&cookie),
        None,
        None,
    );
    assert_eq!(page.matches("class=\"task-row row-tone-").count(), 0);
    let (_, _, page) = browser_request(&w.base_url, "/tasks/1", Some(&cookie), None, None);
    assert!(page.contains("Another evaluation is scheduled"), "{page}");
    assert!(page.contains("Evaluating again at <time"));
    assert!(page.contains("(1 of 1): The worker did not finish"));
    assert!(page.contains("Evaluation 1 of 1 after a failed run scheduled"));
    let (_, _, page) = browser_request(&w.base_url, "/tasks/2", Some(&cookie), None, None);
    assert!(
        page.contains("(2 of 4) because of a temporary blocker: No image &lt;yet&gt;"),
        "{page}"
    );
    assert!(page.contains("Evaluation 2 of 4 after a temporary blocker scheduled"));
    let (code, _, page) = browser_request(&w.base_url, "/tasks/3", Some(&cookie), None, None);
    assert_eq!(code, 200);
    assert!(page.contains("Retrying at <time"), "{page}");
    assert!(page.contains("(2 of 8): GitHub HTTP 503 &lt;script&gt;"));
    assert!(page.contains("Delivery retry 2 of 8 scheduled after a temporary failure"));
    assert!(!page.contains("needs attention"));
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_profiles_require_login_and_show_only_selected_configuration() {
    let w = world_with_setup(Some(UiConfig::new(false)), |o| {
        let optional = o.config.agent_profiles.get("fake").unwrap().clone();
        o.config
            .agent_profiles
            .insert("fake-optional".into(), optional);
        o.config
            .projects
            .get_mut("roles")
            .unwrap()
            .allowed_agent_profiles
            .push("fake-optional".into());
        o.config
            .agent_profiles
            .get_mut("fake")
            .unwrap()
            .model_settings
            .insert(
                "private_setting".into(),
                serde_json::json!("must-not-render"),
            );
    })
    .await;
    assert_eq!(
        browser_request(&w.base_url, "/agent-profiles", None, None, None).0,
        303
    );
    let cookie = login_browser(&w.base_url);
    let (code, _, page) =
        browser_request(&w.base_url, "/agent-profiles", Some(&cookie), None, None);
    assert_eq!(code, 200);
    assert!(page.contains("Agent profiles"));
    assert!(page.contains("No model (scripted)"));
    assert!(page.contains("Worker pool"));
    assert!(!page.contains("must-not-render"));
    assert!(!page.contains("credential_ref"));
    let default_card = page
        .split(r#"<article class="panel agent-card" id="fake">"#)
        .nth(1)
        .unwrap()
        .split("</article>")
        .next()
        .unwrap();
    assert!(default_card.contains("Default for 1 project:"));
    assert!(default_card.contains(r#"Also available for:</span><span class="muted">None</span>"#));
    let optional_card = page
        .split(r#"<article class="panel agent-card" id="fake-optional">"#)
        .nth(1)
        .unwrap()
        .split("</article>")
        .next()
        .unwrap();
    assert!(optional_card.contains("Also available for 1 project:"));
    assert!(optional_card.contains(r#"Default for:</span><span class="muted">None</span>"#));
    let (_, _, projects) = browser_request(&w.base_url, "/projects", Some(&cookie), None, None);
    assert!(projects.contains("/agent-profiles#fake"));
}

#[tokio::test(flavor = "multi_thread")]
async fn ui_incoming_changes_filter_projects_and_paginate_without_scanning() {
    use artidezi_config::model::PullRequestDiscovery;
    use artidezi_store::model::TrackedPullRequest;
    let w = world_with_setup(Some(UiConfig::new(false)), |o| {
        o.config.forges.get_mut("fake").unwrap().web_base_url =
            Some("http://127.0.0.1:3081".into());
        o.config.projects.get_mut("roles").unwrap().pull_requests = Some(PullRequestDiscovery {
            app_sources: Default::default(),
            poll_interval_seconds: 600,
            settle_seconds: 0,
            max_runs_per_pull_request: 3,
            max_active_tasks: 1,
            repositories: vec!["consumer".into()],
            ci_log_context: Default::default(),
            retries: Default::default(),
            handlers: vec![],
        });
        let project = o.config.projects.get_mut("roles").unwrap();
        let mut consumer = project.repositories["role"].clone();
        consumer.remote = "org/library".into();
        project.repositories.insert("consumer".into(), consumer);
        for number in 1..=28 {
            let source = TrackedPullRequest {
                id: format!("pr_{number}"),
                project: "roles".into(),
                repository_id: "consumer".into(),
                forge: "fake".into(),
                remote: "org/library".into(),
                number,
                url: "http://internal.invalid/pull".into(),
                title: format!("Upgrade dependency <script>{number}</script>"),
                closed: number > 2,
                handler_id: "updates".into(),
                observed_head: "a".repeat(40),
                head_observed_at: Timestamp::now(),
                last_task_id: None,
                runs: 1,
                paused: number == 1,

                hold: None,
                status: if number == 2 {
                    "Source PR is closed or merged".into()
                } else {
                    "This head has already been evaluated".into()
                },
                follow_up: None,
                target_conflict: None,
                target_conflict_waived_head: None,
                reevaluations: Default::default(),
                queued_run_task_id: None,
            };
            o.db.save_pull_request_source(&source).unwrap();
        }
        let mut other_project = o.config.projects["roles"].clone();
        other_project
            .repositories
            .get_mut("consumer")
            .unwrap()
            .remote = "org/application".into();
        o.config
            .projects
            .insert("application".into(), other_project);
        let mut other = o.db.get_pull_request_source("pr_1").unwrap();
        other.id = "pr_other".into();
        other.project = "application".into();
        other.remote = "org/application".into();
        other.paused = false;
        other.status =
            artidezi_orchestrator::discovery::target_conflict_status("main", &["justfile".into()]);
        other.target_conflict = Some(artidezi_store::model::TargetConflict {
            head: other.observed_head.clone(),
            target: "b".repeat(40),
            paths: vec!["justfile".into()],
        });
        o.db.save_pull_request_source(&other).unwrap();
        other.status = "This head has already been evaluated".into();
        other.target_conflict = None;
        other.id = "pr_retired".into();
        other.repository_id = "retired".into();
        other.remote = "org/retired".into();
        other.forge = "retired-forge".into();
        other.url = "https://retired.example/org/retired/pulls/1".into();
        o.db.save_pull_request_source(&other).unwrap();
    })
    .await;
    let cookie = login_browser(&w.base_url);
    let (_, _, all) = browser_request(&w.base_url, "/incoming-changes", Some(&cookie), None, None);
    assert_eq!(
        all.matches("class=\"task-row discovery-source row-tone-")
            .count(),
        2
    );
    assert!(all.contains("org/application"));
    assert!(all.contains(">#1</a>"));
    assert!(all.contains("class=\"source-repository\""));
    assert!(all.contains("class=\"source-title-group\">(<a class=\"source-title\""));
    assert!(all.contains("Dry run"));
    assert!(all.contains("Waiting for rebase"));
    assert!(all.contains("/incoming-changes/pr_other/resume"));
    assert!(all.contains("Evaluate anyway"));
    assert!(all.contains(&format!(
        r#"<input type="hidden" name="head" value="{}">"#,
        "a".repeat(40)
    )));
    assert!(all.contains(
        "Conflicts with `main` in `justfile`; waiting for the author or updater to rebase"
    ));
    assert!(all.contains("Discovery off"));
    assert!(all.contains("href=\"https://retired.example/org/retired/pulls/1\""));
    assert!(!all.contains("/incoming-changes/pr_retired/resume"));
    assert!(!all.contains("/incoming-changes/pr_retired/pause"));
    {
        let o = w.state.orchestrator.lock().unwrap();
        let mut retired = o.db.get_pull_request_source("pr_retired").unwrap();
        retired.url = "javascript:alert(1)".into();
        o.db.save_pull_request_source(&retired).unwrap();
    }
    let (_, _, unlinked) = browser_request(
        &w.base_url,
        "/incoming-changes?project=application",
        Some(&cookie),
        None,
        None,
    );
    assert!(!unlinked.contains("href=\"javascript:"));
    assert!(!unlinked.contains("#/pulls/"));
    assert!(unlinked.contains("<span class=\"source-repository\">"));
    assert!(unlinked.contains("<span class=\"source-title-group\">(<span class=\"source-title\">"));
    assert!(all.contains("name=\"project\""));
    assert!(!all.contains("Shadow assessment"));
    let (_, _, projects) = browser_request(&w.base_url, "/projects", Some(&cookie), None, None);
    assert!(projects.contains("http://127.0.0.1:3081/org/role"));
    assert!(projects.contains("1 incoming change"));
    let path = "/incoming-changes?project=roles";
    let (code, _, open) = browser_request(&w.base_url, path, Some(&cookie), None, None);
    assert_eq!(code, 200);
    assert_eq!(
        open.matches("class=\"task-row discovery-source row-tone-")
            .count(),
        0
    );
    assert!(!open.contains("org/library"));
    assert!(!open.contains("consumer #"));
    assert!(!open.contains("org/application"));
    assert!(open.contains("value=\"roles\" selected"));
    let (_, _, paused) = browser_request(
        &w.base_url,
        "/incoming-changes?filter=paused",
        Some(&cookie),
        None,
        None,
    );
    assert_eq!(
        paused
            .matches("class=\"task-row discovery-source row-tone-")
            .count(),
        1
    );
    assert!(paused.contains("org/library"));
    assert!(paused.contains(">#1</a>"));
    assert!(paused.contains("http://127.0.0.1:3081/org/library/pull/1"));
    assert!(paused.contains("Upgrade dependency &lt;script&gt;1&lt;/script&gt;"));
    assert!(paused.contains("Resume evaluations"));
    let (_, _, no_match) = browser_request(
        &w.base_url,
        "/incoming-changes?project=missing",
        Some(&cookie),
        None,
        None,
    );
    assert!(!no_match.contains("class=\"task-row discovery-source row-tone-"));
    assert!(no_match.contains("Discovery is off"));
    assert!(!no_match.contains("Scan now"));
    let (_, _, history) = browser_request(
        &w.base_url,
        &format!("{path}&filter=history&q=dependency"),
        Some(&cookie),
        None,
        None,
    );
    assert_eq!(
        history
            .matches("class=\"task-row discovery-source row-tone-")
            .count(),
        25
    );
    assert!(history.contains("Page 1 of 2 · 27 changes"));
    assert!(history.contains("filter=history&amp;q=dependency&amp;page=2"));
    assert!(!history.contains("Pause evaluations"));
    let (_, _, second) = browser_request(
        &w.base_url,
        &format!("{path}&filter=history&q=dependency&page=2"),
        Some(&cookie),
        None,
        None,
    );
    assert_eq!(
        second
            .matches("class=\"task-row discovery-source row-tone-")
            .count(),
        2
    );
    assert!(second.contains("org/library"));
    assert!(second.contains(">#2</a>"));
    assert!(
        w.state
            .orchestrator
            .lock()
            .unwrap()
            .db
            .list_tasks(None)
            .unwrap()
            .is_empty()
    );
    // Mutations remain CSRF protected. They preserve only structured, locally rendered filters.
    let csrf = page_csrf(&all);
    for action in [
        "/incoming-changes/scan",
        "/incoming-changes/pr_other/pause",
        "/incoming-changes/pr_other/resume",
    ] {
        assert_eq!(
            browser_request(
                &w.base_url,
                action,
                Some(&cookie),
                Some(&w.base_url),
                Some(&[("csrf", "wrong")])
            )
            .0,
            403
        );
    }
    let fields = [
        ("csrf", csrf.as_str()),
        ("project", "application"),
        ("filter", "paused"),
        ("q", "dependency & more"),
        ("page", "2"),
    ];
    let (code, headers, body) = browser_request(
        &w.base_url,
        "/incoming-changes/pr_other/pause",
        Some(&cookie),
        Some(&w.base_url),
        Some(&fields),
    );
    assert_eq!(code, 303, "{body}");
    assert_eq!(
        headers["location"],
        "/incoming-changes?project=application&filter=paused&q=dependency%20%26%20more&page=2"
    );
    assert!(
        w.state
            .orchestrator
            .lock()
            .unwrap()
            .db
            .get_pull_request_source("pr_other")
            .unwrap()
            .paused
    );
    {
        let mut o = w.state.orchestrator.lock().unwrap();
        o.config
            .projects
            .get_mut("roles")
            .unwrap()
            .pull_requests
            .as_mut()
            .unwrap()
            .repositories
            .clear();
    }
    assert_eq!(
        browser_request(
            &w.base_url,
            "/incoming-changes/scan",
            Some(&cookie),
            Some(&w.base_url),
            Some(&[("csrf", csrf.as_str()), ("project", "roles")])
        )
        .0,
        303
    );
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(8)))
        .http_status_as_error(false)
        .build()
        .into();
    let mut response = agent
        .post(format!("{}/incoming-changes/scan", w.base_url))
        .header("Cookie", &cookie)
        .header("Origin", &w.base_url)
        .header("Accept", "application/json")
        .send_form([("csrf", csrf.as_str()), ("project", "roles")])
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.headers()["content-type"], "application/json");
    let report: serde_json::Value = response.body_mut().read_json().unwrap();
    assert_eq!(report["queued"], serde_json::json!([]));
    assert_eq!(report["errors"], serde_json::json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn github_projects_allow_manual_tasks_without_manual_publication_effects() {
    let w = world_with_setup(Some(UiConfig::new(false)), |o| {
        let f = o.config.forges.get_mut("fake").unwrap();
        f.provider = artidezi_config::model::ForgeProvider::Github;
        f.api_base_url = "https://api.github.com".into();
        f.github_app = Some(artidezi_config::model::GithubApp {
            client_id: "Iv.fixture".into(),
            installation_id: 42,
            account: "org".into(),
        });
        o.config
            .projects
            .get_mut("roles")
            .unwrap()
            .effects
            .publish_adaptation_merge_requests = false;
        assert!(artidezi_config::validate(&o.config).is_empty());
    })
    .await;
    let cookie = login_browser(&w.base_url);
    let (_, _, projects) = browser_request(&w.base_url, "/projects", Some(&cookie), None, None);
    assert!(
        !projects.contains("Dry run"),
        "No discovery rule is configured yet"
    );
    assert!(projects.contains("/tasks/new?project=roles"));
    for path in ["/tasks/new?project=roles", "/tasks/new"] {
        let (_, _, page) = browser_request(&w.base_url, path, Some(&cookie), None, None);
        assert!(!page.contains("Incoming changes only"));
        assert!(page.contains("id=\"create-task\""));
        assert!(page.contains(r#"<option value="roles" selected>roles</option>"#));
    }
    assert!(
        w.state
            .orchestrator
            .lock()
            .unwrap()
            .db
            .list_tasks(None)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn publication_retry_requires_a_session_and_csrf_before_accessing_a_task() {
    let w = world_with_ui(Some(UiConfig::new(false))).await;
    let cookie = login_browser(&w.base_url);
    for (cookie, origin) in [
        (None, Some(w.base_url.as_str())),
        (Some(cookie.as_str()), None),
        (Some(cookie.as_str()), Some(w.base_url.as_str())),
    ] {
        for path in [
            "/tasks/unknown/retry-publication",
            "/tasks/unknown/authorize-workflow-changes",
        ] {
            let (code, _, _) = browser_request(
                &w.base_url,
                path,
                cookie,
                origin,
                Some(&[
                    ("csrf", "invalid"),
                    ("attempt_id", "a"),
                    ("attempt_record_sha256", "b"),
                ]),
            );
            assert!(
                code == 303 || code == 403,
                "unauthorized request must not reach task lookup: {code}"
            );
        }
    }
}

/// A task held for its attempt's workflow changes, made by `files` (shell commands that also
/// `git add` CHANGES.md and the files). Returns its ID and number.
async fn held_workflow_task(w: &World, files: &str) -> (String, u64) {
    let (status, task) = admin(
        &w.base_url,
        "POST",
        "/admin/v1/tasks",
        Some(
            serde_json::json!({"project": "roles", "instructions": "Record a change.", "created_by": "slavi"}),
        ),
        "admin-secret",
    );
    assert_eq!(status, 200, "{task}");
    let task_id = task["id"].as_str().unwrap().to_owned();
    let number = task["number"].as_u64().unwrap();
    let agent = proposal_script().replace("git add CHANGES.md", files);
    let d = daemon_running(w, "worker-secret", &agent);
    assert!(
        tokio::task::spawn_blocking(move || d.run_once())
            .await
            .unwrap()
            .unwrap()
    );
    (task_id, number)
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_changes_are_shown_and_authorized_from_the_task_page() {
    let w = world_with_ui(Some(UiConfig::new(false))).await;
    let base = w.base_url.clone();
    let (task_id, number) = held_workflow_task(
        &w,
        "mkdir -p .github/workflows\nprintf 'name: <b>ci</b>\\non: [push]\\n' > .github/workflows/ci.yml\nprintf 'name: dé\\n' > '.github/workflows/de\"ploy ✓.yml'\ngit add CHANGES.md .github/workflows",
    )
    .await;
    let state = |w: &World| {
        let o = w.state.orchestrator.lock().unwrap();
        (
            o.db.get_task(&task_id).unwrap().state,
            o.db.list_merge_requests(&task_id).unwrap().len(),
        )
    };
    assert_eq!(state(&w), (artidezi_store::model::TaskState::NeedsHuman, 0));

    let cookie = login_browser(&base);
    let (status, _, page) = browser_request(
        &base,
        &format!("/tasks/{number}"),
        Some(&cookie),
        None,
        None,
    );
    assert_eq!(status, 200);
    assert!(
        page.contains("<h2>Authorize workflow changes</h2>"),
        "{page}"
    );
    assert!(page.contains("They are shown below."));
    assert!(!page.contains("task-specific human authorization"));
    assert!(page.contains("<code>.github/workflows/ci.yml</code>"));
    assert!(page.contains("name: &lt;b&gt;ci&lt;/b&gt;"));
    assert!(page.contains("<code>.github/workflows/de&quot;ploy ✓.yml</code>"));
    assert!(page.contains("<h2>.github/workflows/de&quot;ploy ✓.yml</h2>"));
    assert!(page.contains("name: dé"));
    assert!(!page.contains("<b>ci</b>"));
    assert!(
        !page.contains("CHANGES.md</h2>"),
        "only workflow files are shown"
    );
    assert!(page.contains(&format!(
        r#"action="/tasks/{number}/authorize-workflow-changes""#
    )));
    let value = |name: &str| {
        let marker = format!(r#"name="{name}" value=""#);
        let start = page.find(&marker).unwrap() + marker.len();
        page[start..start + page[start..].find('"').unwrap()].to_owned()
    };
    let attempt_id = value("attempt_id");
    let digest = value("attempt_record_sha256");
    let csrf = page_csrf(&page);
    let path = format!("/tasks/{number}/authorize-workflow-changes");

    // Another attempt's digest is refused and changes nothing.
    let (status, _, _) = browser_request(
        &base,
        &path,
        Some(&cookie),
        Some(&base),
        Some(&[
            ("csrf", csrf.as_str()),
            ("attempt_id", attempt_id.as_str()),
            ("attempt_record_sha256", &"0".repeat(64)),
        ]),
    );
    assert_eq!(status, 400);
    assert_eq!(state(&w), (artidezi_store::model::TaskState::NeedsHuman, 0));

    let (status, headers, _) = browser_request(
        &base,
        &path,
        Some(&cookie),
        Some(&base),
        Some(&[
            ("csrf", csrf.as_str()),
            ("attempt_id", attempt_id.as_str()),
            ("attempt_record_sha256", digest.as_str()),
        ]),
    );
    assert_eq!(status, 303);
    assert_eq!(headers["location"], format!("/tasks/{number}"));
    assert_eq!(
        state(&w),
        (artidezi_store::model::TaskState::AwaitingReview, 1)
    );
    let o = w.state.orchestrator.lock().unwrap();
    let grant =
        o.db.list_events(&task_id)
            .unwrap()
            .into_iter()
            .find(|event| event.kind == "publication.workflow_authorized")
            .unwrap();
    assert_eq!(grant.actor, "user:test-admin (Test admin)");
    assert_eq!(grant.attempt_id.as_deref(), Some(attempt_id.as_str()));
    assert_eq!(grant.payload["attempt_record_sha256"], digest.as_str());
    drop(o);
    let (_, _, page) = browser_request(
        &base,
        &format!("/tasks/{number}"),
        Some(&cookie),
        None,
        None,
    );
    assert!(!page.contains("<h2>Authorize workflow changes</h2>"));
    assert!(page.contains("Workflow changes authorized"));
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_changes_that_cant_be_shown_cant_be_authorized_from_the_task_page() {
    let w = world_with_ui(Some(UiConfig::new(false))).await;
    let (_, number) = held_workflow_task(
        &w,
        "mkdir -p .github/workflows\nprintf 'name: ci\\n' > .github/workflows/ci.yml\nprintf 'a\\000b\\n' > .github/workflows/blob.yml\ngit add CHANGES.md .github/workflows",
    )
    .await;
    let cookie = login_browser(&w.base_url);
    let (status, _, page) = browser_request(
        &w.base_url,
        &format!("/tasks/{number}"),
        Some(&cookie),
        None,
        None,
    );
    assert_eq!(status, 200);
    assert!(
        page.contains("<h2>Authorize workflow changes</h2>"),
        "{page}"
    );
    assert!(page.contains("<code>.github/workflows/blob.yml</code>"));
    assert!(
        page.contains("can't show all of these changes here"),
        "{page}"
    );
    assert!(!page.contains("authorize-workflow-changes\""));
    assert!(!page.contains(r#"name="attempt_record_sha256""#));
}

#[tokio::test(flavor = "multi_thread")]
async fn artifact_retention_admin_preview_apply_and_expired_attempt_ui() {
    let w = world_with_setup(Some(UiConfig::new(false)), |o| {
        o.config.instance.artifact_retention = Some(artidezi_config::model::ArtifactRetention {
            completed_task_bundle_retention_seconds: 86400,
            orphan_grace_seconds: 86400,
            cleanup_interval_seconds: 3600,
        });
        let task = o
            .create_manual_task("roles", "Retention fixture", "test", &Default::default())
            .unwrap();
        o.close_task(&task.id, "test").unwrap();
        // Simulate a pass interrupted after recording expiry but before unlinking inputs.
        o.db.expire_task_inputs(&task.id, Timestamp::now()).unwrap();
    })
    .await;
    let path = "/admin/v1/artifacts/cleanup";
    let (status, _) = admin(
        &w.base_url,
        "POST",
        path,
        Some(serde_json::json!({"apply": true})),
        "worker-secret",
    );
    assert_eq!(status, 403);
    let (status, preview) = admin(
        &w.base_url,
        "POST",
        path,
        Some(serde_json::json!({})),
        "admin-secret",
    );
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["dry_run"], true);
    assert!(preview["reclaimable_bytes"].as_u64().unwrap() > 0);
    let cookie = login_browser(&w.base_url);
    let (_, _, before) = browser_request(&w.base_url, "/tasks/1", Some(&cookie), None, None);
    assert!(!before.contains("Frozen repository inputs expired"));
    let (status, applied) = admin(
        &w.base_url,
        "POST",
        path,
        Some(serde_json::json!({"apply": true})),
        "admin-secret",
    );
    assert_eq!(status, 200, "{applied}");
    assert_eq!(applied["removed_bytes"], preview["reclaimable_bytes"]);
    let (status, _, after) = browser_request(&w.base_url, "/tasks/1", Some(&cookie), None, None);
    assert_eq!(status, 200);
    assert!(after.contains("Frozen repository inputs expired"));
    let (status, repeated) = admin(
        &w.base_url,
        "POST",
        path,
        Some(serde_json::json!({"apply": true})),
        "admin-secret",
    );
    assert_eq!(status, 200, "{repeated}");
    assert_eq!(repeated["removed_bytes"], 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_configuration_decides_which_workers_exist() {
    let w = world_with_ui(Some(UiConfig::new(false))).await;
    let status = |id: &str, token: &str| {
        let body = serde_json::json!({"worker_pool":"personal","worker_id":id,"quarantined":false});
        admin(&w.base_url, "POST", "/worker/v1/status", Some(body), token)
    };
    assert_eq!(status("w1", "worker-secret").0, 204);
    let (code, body) = status("w2", "worker-secret");
    assert_eq!(code, 403);
    assert!(body.to_string().contains("personal/w1"));
    assert_eq!(status("unlisted", "worker-secret").0, 403);
    assert_eq!(status("w2", "not-a-token").0, 403);

    let cookie = login_browser(&w.base_url);
    let (_, _, page) = browser_request(&w.base_url, "/workers", Some(&cookie), None, None);
    assert_eq!(page.matches("Never connected").count(), 1);

    let mut config = w.state.orchestrator.lock().unwrap().config.clone();
    let pool = config.worker_pools.get_mut("personal").unwrap();
    let removed = pool.workers.remove("w1").unwrap();
    pool.workers.insert("w3".into(), removed);
    let mut forges: BTreeMap<String, Box<dyn ForgeAdapter>> = BTreeMap::new();
    forges.insert("fake".into(), Box::new(w.forge.clone()));
    let reopened = Orchestrator::open(config, &w.root.join("data"), forges).unwrap();
    assert!(reopened.db.list_workers().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_waiting_for_disk_space_shows_until_it_reports_otherwise() {
    let w = world_with_ui(Some(UiConfig::new(false))).await;
    let report = |body: serde_json::Value| {
        admin(
            &w.base_url,
            "POST",
            "/worker/v1/status",
            Some(body),
            "worker-secret",
        )
        .0
    };
    let waiting = serde_json::json!({"worker_pool":"personal","worker_id":"w1","quarantined":false,"waiting_for_disk":true});
    assert_eq!(report(waiting), 204);
    let workers = admin(
        &w.base_url,
        "GET",
        "/admin/v1/workers",
        None,
        "admin-secret",
    )
    .1;
    assert_eq!(workers[0]["waiting_for_disk"], true);
    let cookie = login_browser(&w.base_url);
    let (_, _, page) = browser_request(&w.base_url, "/workers", Some(&cookie), None, None);
    assert!(page.contains("Waiting for disk space"));

    // The field is left out when false, as a worker sends it.
    let clear = serde_json::json!({"worker_pool":"personal","worker_id":"w1","quarantined":false});
    assert_eq!(report(clear), 204);
    let workers = admin(
        &w.base_url,
        "GET",
        "/admin/v1/workers",
        None,
        "admin-secret",
    )
    .1;
    assert_eq!(workers[0]["waiting_for_disk"], false);
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_status_and_drain_are_authenticated_durable_and_csrf_protected() {
    let w = world_with_ui(Some(UiConfig::new(false))).await;
    let status = serde_json::json!({"worker_pool":"personal","worker_id":"w1","quarantined":true});
    assert_eq!(
        admin(
            &w.base_url,
            "POST",
            "/worker/v1/status",
            Some(status.clone()),
            "admin-secret"
        )
        .0,
        403
    );
    assert_eq!(
        admin(
            &w.base_url,
            "POST",
            "/worker/v1/status",
            Some(status),
            "worker-secret"
        )
        .0,
        204
    );
    assert_eq!(
        admin(
            &w.base_url,
            "GET",
            "/admin/v1/workers",
            None,
            "worker-secret"
        )
        .0,
        403
    );
    let workers = admin(
        &w.base_url,
        "GET",
        "/admin/v1/workers",
        None,
        "admin-secret",
    )
    .1;
    assert_eq!(workers[0]["quarantined"], true);
    let cookie = login_browser(&w.base_url);
    let (code, _, page) = browser_request(&w.base_url, "/workers", Some(&cookie), None, None);
    assert_eq!(code, 200);
    assert!(page.contains("Quarantined"));
    assert!(page.contains("w1"));
    let csrf = page_csrf(&page);
    assert_eq!(
        admin(
            &w.base_url,
            "POST",
            "/admin/v1/maintenance",
            Some(serde_json::json!({"discovery_paused":true})),
            "worker-secret"
        )
        .0,
        403
    );
    assert_eq!(
        browser_request(
            &w.base_url,
            "/workers/maintenance",
            Some(&cookie),
            Some(&w.base_url),
            Some(&[("csrf", "wrong"), ("discovery_paused", "true")])
        )
        .0,
        403
    );
    assert_eq!(
        browser_request(
            &w.base_url,
            "/workers/maintenance",
            Some(&cookie),
            Some(&w.base_url),
            Some(&[("csrf", csrf.as_str()), ("discovery_paused", "true")])
        )
        .0,
        303
    );
    assert_eq!(
        admin(
            &w.base_url,
            "GET",
            "/admin/v1/maintenance",
            None,
            "admin-secret"
        )
        .1["discovery_paused"],
        true
    );
    assert_eq!(
        admin(
            &w.base_url,
            "POST",
            "/admin/v1/maintenance",
            Some(serde_json::json!({"discovery_paused":false})),
            "admin-secret"
        )
        .0,
        204
    );
    let mut form = vec![
        ("csrf", "wrong"),
        ("worker_pool", "personal"),
        ("worker_id", "w1"),
        ("drained", "true"),
    ];
    assert_eq!(
        browser_request(
            &w.base_url,
            "/workers/drain",
            Some(&cookie),
            Some(&w.base_url),
            Some(&form)
        )
        .0,
        403
    );
    form[0] = ("csrf", &csrf);
    assert_eq!(
        browser_request(
            &w.base_url,
            "/workers/drain",
            Some(&cookie),
            Some(&w.base_url),
            Some(&form)
        )
        .0,
        303
    );
    let workers = admin(
        &w.base_url,
        "GET",
        "/admin/v1/workers",
        None,
        "admin-secret",
    )
    .1;
    assert_eq!(workers[0]["drained"], true);
    assert_eq!(
        admin(
            &w.base_url,
            "POST",
            "/worker/v1/status",
            Some(
                serde_json::json!({"worker_pool":"personal","worker_id":"w1","quarantined":false})
            ),
            "worker-secret"
        )
        .0,
        204
    );
    let workers = admin(
        &w.base_url,
        "GET",
        "/admin/v1/workers",
        None,
        "admin-secret",
    )
    .1;
    assert_eq!(workers[0]["drained"], true);
    assert_eq!(workers[0]["quarantined"], false);
    assert_eq!(
        admin(
            &w.base_url,
            "POST",
            "/admin/v1/workers/drain",
            Some(serde_json::json!({"worker_pool":"personal","worker_id":"w1","drained":false})),
            "admin-secret"
        )
        .0,
        204
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn attention_page_filters_by_grants_and_snoozes_per_user() {
    use artidezi_store::model::TaskState;

    let mut config = artidezi_config::parse(CONFIG).unwrap();
    let mut hidden = config.projects["roles"].clone();
    hidden.description = "Hidden project".into();
    config.projects.insert("other".into(), hidden);
    config.instance.attention.grace.decision_seconds = 0;
    config.instance.attention.grace.system_seconds = 0;
    let w = world_configured_with(
        Some(UiConfig::new(false)),
        Duration::from_secs(60),
        config,
        |_| {},
    )
    .await;
    {
        let o = w.state.orchestrator.lock().unwrap();
        for user in [
            test_ui_user("owner", "Owner", true, BTreeMap::new()),
            test_ui_user(
                "reader",
                "Reader",
                false,
                BTreeMap::from([("roles".into(), UiGrant::Read)]),
            ),
        ] {
            o.db.create_ui_user(&user).unwrap();
        }
    }
    let base = &w.base_url;
    let mut numbers = BTreeMap::new();
    for (project, instructions) in [
        ("roles", "<script>alert(1)</script> Upgrade the role"),
        ("other", "Hidden decision"),
    ] {
        let (status, task) = admin(
            base,
            "POST",
            "/admin/v1/tasks",
            Some(serde_json::json!({"project": project, "instructions": instructions})),
            "admin-secret",
        );
        assert_eq!(status, 200);
        let id = task["id"].as_str().unwrap().to_owned();
        numbers.insert(project, (id.clone(), task["number"].as_i64().unwrap()));
        let mut o = w.state.orchestrator.lock().unwrap();
        o.db.set_task_state(&id, TaskState::NeedsHuman, "test")
            .unwrap();
    }
    // The other project's queued attempt waits with no worker: an instance problem.
    let (other_id, _) = numbers["other"].clone();
    {
        let mut o = w.state.orchestrator.lock().unwrap();
        o.db.set_task_state(&other_id, TaskState::Working, "test")
            .unwrap();
        o.db.set_task_state(&other_id, TaskState::NeedsHuman, "test")
            .unwrap();
        o.project_attention_at(Timestamp::now()).unwrap();
    }
    let (role_id, role_number) = numbers["roles"].clone();
    let role_subject = format!("task:{role_id}");
    let badge = |page: &str, count: usize| {
        page.contains(&format!(
            "title=\"Items that need a person\">{count}</span>"
        ))
    };

    let reader = login_named_browser(base, "reader", UI_PASSWORD);
    let (code, headers, _) = browser_request(base, "/", Some(&reader), None, None);
    assert_eq!(
        (code, headers["location"].to_str().unwrap()),
        (303, "/attention")
    );
    let (code, _, page) = browser_request(base, "/attention", Some(&reader), None, None);
    assert_eq!(code, 200);
    assert!(page.contains("<h1>Attention</h1>"));
    assert!(page.contains("Needs a decision"));
    assert!(!page.contains(">System<"), "System is for administrators");
    assert!(page.contains(&format!(
        "<a class=\"text-link attention-link\" href=\"/tasks/{role_number}\">Task #{role_number}</a>"
    )));
    assert!(
        page.contains(r#"<span class="status attention-pill decision">Decision needed</span>"#)
    );
    assert!(page.contains(r#"data-waiting-time>waiting "#));
    assert!(page.contains("&lt;script&gt;alert(1)&lt;/script&gt; Upgrade the role"));
    assert!(!page.contains("<script>alert(1)"));
    assert!(!page.contains("Hidden decision"));
    assert!(page.contains("Snooze 7 days") && page.contains("Until it changes"));
    assert!(page.contains("href=\"/workers\">0/2</a>"));
    assert!(badge(&page, 1), "{page}");
    // Asking for the System tab as a reader shows decisions.
    let (_, _, page) = browser_request(base, "/attention?tab=system", Some(&reader), None, None);
    assert!(page.contains("Decision needed"));

    let owner = login_named_browser(base, "owner", UI_PASSWORD);
    let (_, _, page) = browser_request(base, "/attention", Some(&owner), None, None);
    assert!(
        page.contains("Hidden decision") && badge(&page, 3),
        "{page}"
    );
    let (_, _, page) = browser_request(base, "/attention?tab=system", Some(&owner), None, None);
    assert!(page.contains("No worker available") && page.contains("Worker pool personal"));

    let (_, _, page) = browser_request(base, "/attention", Some(&reader), None, None);
    let csrf = page_csrf(&page);
    let snooze = |cookie: &str, subject: &str, duration: &str, csrf: &str| {
        browser_request(
            base,
            "/attention/snooze",
            Some(cookie),
            Some(base),
            Some(&[
                ("csrf", csrf),
                ("subject", subject),
                ("episode", "1"),
                ("revision", "1"),
                ("duration", duration),
                ("tab", "decision"),
            ]),
        )
    };
    assert_eq!(snooze(&reader, &role_subject, "7d", "wrong").0, 403);
    assert_eq!(snooze(&reader, &role_subject, "forever", &csrf).0, 400);
    // Items outside the reader's grants don't exist for them.
    assert_eq!(
        snooze(&reader, &format!("task:{other_id}"), "7d", &csrf).0,
        404
    );
    assert_eq!(snooze(&reader, "pool:personal", "7d", &csrf).0, 404);
    let (code, headers, _) = snooze(&reader, &role_subject, "change", &csrf);
    assert_eq!(
        (code, headers["location"].to_str().unwrap()),
        (303, "/attention?tab=decision")
    );

    let (_, _, page) = browser_request(base, "/attention", Some(&reader), None, None);
    assert!(badge(&page, 0));
    assert!(page.contains("Nothing needs a decision"));
    let (_, _, page) = browser_request(base, "/attention?tab=snoozed", Some(&reader), None, None);
    assert!(page.contains("Snoozed until it changes") && page.contains("Unsnooze"));
    // Snoozes are personal.
    let (_, _, page) = browser_request(base, "/attention", Some(&owner), None, None);
    assert!(badge(&page, 3));

    let (code, _, _) = snooze(&reader, &role_subject, "1d", &csrf);
    assert_eq!(code, 303);
    let (_, _, page) = browser_request(base, "/attention?tab=snoozed", Some(&reader), None, None);
    assert!(page.contains("Snoozed until <time"));
    let (code, _, _) = browser_request(
        base,
        "/attention/unsnooze",
        Some(&reader),
        Some(base),
        Some(&[
            ("csrf", &csrf),
            ("subject", &role_subject),
            ("episode", "1"),
            ("tab", "snoozed"),
        ]),
    );
    assert_eq!(code, 303);
    let (_, _, page) = browser_request(base, "/attention", Some(&reader), None, None);
    assert!(badge(&page, 1));

    // A resolved item can no longer be snoozed.
    {
        let mut o = w.state.orchestrator.lock().unwrap();
        o.db.set_task_state(&role_id, TaskState::Closed, "test")
            .unwrap();
        o.project_attention_at(Timestamp::now()).unwrap();
    }
    assert_eq!(snooze(&reader, &role_subject, "7d", &csrf).0, 404);
    let (_, _, page) = browser_request(base, "/attention", Some(&reader), None, None);
    assert!(badge(&page, 0));
}

fn notifications_config(email: bool) -> artidezi_config::Config {
    use artidezi_config::model::{
        EmailNotifications, Notifications, Smtp, SmtpTls, UiAccessConfig, UiAccountConfig,
    };
    let mut config = artidezi_config::parse(CONFIG).unwrap();
    let mut hidden = config.projects["roles"].clone();
    hidden.description = "Hidden project".into();
    config.projects.insert("other".into(), hidden);
    config.instance.web_base_url = Some("https://artidezi.example.com".into());
    if email {
        config.instance.notifications = Some(Notifications {
            email: Some(EmailNotifications {
                smtp: Smtp {
                    host: "localhost".into(),
                    port: 25,
                    tls: SmtpTls::None,
                    username: None,
                    password_ref: None,
                    timeout_seconds: 5,
                },
                from_address: "artidezi@example.com".into(),
                from_name: None,
                max_items_per_message: 50,
            }),
            ntfy: None,
        });
    }
    let account = |email: Option<&str>| UiAccountConfig {
        display_name: "User".into(),
        initial_password_hash: test_ui_hash(),
        disabled: false,
        instance_admin: false,
        grants: BTreeMap::new(),
        email: email.map(str::to_owned),
        ntfy_topic: None,
    };
    config.ui_access = Some(UiAccessConfig {
        schema_version: 1,
        accounts: BTreeMap::from([
            ("reader".into(), account(Some("reader@example.com"))),
            ("owner".into(), account(None)),
        ]),
    });
    config
}

/// [`notifications_config`] with an ntfy server and a topic for every account, or none.
fn with_ntfy(mut config: artidezi_config::Config, topics: bool) -> artidezi_config::Config {
    let notifications = config.instance.notifications.get_or_insert_default();
    notifications.ntfy = Some(artidezi_config::model::NtfyNotifications {
        base_url: "https://ntfy.example.com".into(),
        token_ref: Some("ntfy-token".into()),
        username: None,
        password_ref: None,
        max_items_per_message: 10,
        timeout_seconds: 5,
    });
    if topics {
        for (id, account) in &mut config.ui_access.as_mut().unwrap().accounts {
            account.ntfy_topic = Some(format!("artidezi-{id}"));
        }
    }
    config
}

#[tokio::test(flavor = "multi_thread")]
async fn subscriptions_choose_email_or_ntfy_among_the_accounts_destinations() {
    use artidezi_store::model::DigestDestination;
    let w = world_configured_with(
        Some(UiConfig::new(false)),
        Duration::from_secs(60),
        with_ntfy(notifications_config(true), true),
        |_| {},
    )
    .await;
    {
        let o = w.state.orchestrator.lock().unwrap();
        for user in [
            test_ui_user("owner", "Owner", true, BTreeMap::new()),
            test_ui_user(
                "reader",
                "Reader",
                false,
                BTreeMap::from([("roles".into(), UiGrant::Read)]),
            ),
        ] {
            o.db.create_ui_user(&user).unwrap();
        }
    }
    let base = &w.base_url;
    let reader = login_named_browser(base, "reader", UI_PASSWORD);
    let (_, _, page) = browser_request(base, "/account", Some(&reader), None, None);
    assert!(page.contains(
        "sent by email to <strong>reader@example.com</strong> or by ntfy to your topic <code class=\"topic\">artidezi-reader</code> on <strong>ntfy.example.com</strong> (set by the operator)"
    ), "{page}");
    let csrf = page_csrf(&page);
    // Both destinations are offered, email first; nothing lets the user type one.
    let (_, _, page) =
        browser_request(base, "/account?subscription=new", Some(&reader), None, None);
    assert!(page.contains("<legend>Send to</legend>"));
    assert!(
        page.contains(r#"<input type="radio" name="destination" value="email" checked required>"#),
        "{page}"
    );
    assert!(page.contains(r#"<input type="radio" name="destination" value="ntfy" required>"#));
    assert!(
        page.contains("Short push message to your topic <code class=\"topic\">artidezi-reader</code> on ntfy.example.com, listing up to 10 items")
    );
    assert!(!page.contains(r#"name="topic""#) && !page.contains(r#"type="url""#));

    let save = |cookie: &str, csrf: &str, destination: &str| {
        let fields: Vec<(&str, &str)> = vec![
            ("csrf", csrf),
            ("id", ""),
            ("version", "0"),
            ("name", "Phone"),
            ("destination", destination),
            ("cadence", "immediate"),
            ("time", "09:00"),
            ("scope", "all"),
            ("kind", "decision"),
        ];
        browser_request(
            base,
            "/account/notifications",
            Some(cookie),
            Some(base),
            Some(&fields),
        )
    };
    assert_eq!(save(&reader, &csrf, "webhook").0, 400);
    assert_eq!(save(&reader, &csrf, "ntfy").0, 303);
    let (_, _, page) = browser_request(base, "/account", Some(&reader), None, None);
    assert!(
        page.contains(r#"</svg>ntfy</span>"#),
        "the card names the destination"
    );
    let stored = {
        let o = w.state.orchestrator.lock().unwrap();
        o.db.list_attention_subscriptions(Some("reader")).unwrap()
    };
    assert_eq!(stored[0].destination, DigestDestination::Ntfy);
    let edit = format!("/account?subscription={}", stored[0].id);
    let (_, _, page) = browser_request(base, &edit, Some(&reader), None, None);
    assert!(page.contains(r#"value="ntfy" checked required>"#));

    // ntfy goes away: the subscription stays, says why it is not sent, and is not silently
    // switched to email; coverage counts it as not sent.
    let off = reopen_with_ui(&w, notifications_config(true), UiConfig::new(false)).await;
    let reader = login_named_browser(&off, "reader", UI_PASSWORD);
    let (_, _, page) = browser_request(&off, "/account", Some(&reader), None, None);
    assert!(page.contains(r#"<span class="badge failing">Not sent</span>"#));
    assert!(page.contains(r#"<p class="subscription-error" role="status"><svg"#));
    assert!(page.contains(
        "Not sent: ntfy is not set up on this instance. Edit it to choose another destination.</p>"
    ));
    assert!(
        page.contains("sent by email to <strong>reader@example.com</strong> (set by the operator)")
    );
    // Editing it names the destination that went away and chooses nothing in its place.
    let (_, _, page) = browser_request(&off, &edit, Some(&reader), None, None);
    assert!(page.contains(r#"<p class="field-help destination-gone" id="destination-gone">"#));
    assert!(page.contains("This subscription sends to ntfy, which is not available now: ntfy is not set up on this instance. Choose where to send it.</p>"));
    assert!(
        page.contains(
            r#"<input type="radio" name="destination" value="email" required aria-describedby="destination-gone">"#
        ),
        "the only destination left is not chosen by itself: {page}"
    );
    assert!(!page.contains(r#"value="email" checked"#));
    // A post without a destination, such as a form from before destinations existed, does not
    // move the edited subscription to email; the form shows it as it was.
    let csrf = page_csrf(&page);
    let version = stored[0].version.to_string();
    let (code, _, page) = {
        let fields: Vec<(&str, &str)> = vec![
            ("csrf", &csrf),
            ("id", &stored[0].id),
            ("version", &version),
            ("name", "Phone"),
            ("cadence", "daily"),
            ("time", "09:00"),
            ("scope", "all"),
            ("kind", "decision"),
        ];
        browser_request(
            &off,
            "/account/notifications",
            Some(&reader),
            Some(&off),
            Some(&fields),
        )
    };
    assert_eq!(code, 400);
    assert!(page.contains("Choose where the digest is sent"), "{page}");
    assert!(page.contains("This subscription sends to ntfy, which is not available now"));
    assert!(!page.contains(r#"value="email" checked"#), "{page}");
    let stored_now = {
        let o = w.state.orchestrator.lock().unwrap();
        o.db.list_attention_subscriptions(Some("reader")).unwrap()
    };
    assert_eq!(stored_now.len(), 1);
    assert_eq!(stored_now[0].destination, DigestDestination::Ntfy);
    assert_eq!(stored_now[0].version, stored[0].version);
    let (_, _, page) = browser_request(&off, "/attention", Some(&reader), None, None);
    assert!(page.contains("Digests are not sent: ntfy is not set up on this instance."));
    let (_, _, page) = browser_request(&off, "/account/coverage", Some(&reader), None, None);
    assert!(
        page.contains(r#"<span class="badge failing">Not sent</span>"#),
        "{page}"
    );
    assert!(page.contains("ntfy · Needs a decision"));
    assert!(page.contains("Digests are not sent: ntfy is not set up on this instance."));

    // An account with a topic only is offered ntfy alone, preselected; email is refused.
    let mut config = with_ntfy(notifications_config(true), true);
    config
        .ui_access
        .as_mut()
        .unwrap()
        .accounts
        .get_mut("reader")
        .unwrap()
        .email = None;
    let push_only = reopen_with_ui(&w, config, UiConfig::new(false)).await;
    let reader = login_named_browser(&push_only, "reader", UI_PASSWORD);
    let (_, _, page) = browser_request(
        &push_only,
        "/account?subscription=new",
        Some(&reader),
        None,
        None,
    );
    assert!(
        page.contains(r#"<input type="radio" name="destination" value="ntfy" checked>"#),
        "{page}"
    );
    assert!(!page.contains(r#"value="email""#));
    let csrf = page_csrf(&page);
    let (code, _, page) = {
        let fields: Vec<(&str, &str)> = vec![
            ("csrf", &csrf),
            ("id", ""),
            ("version", "0"),
            ("name", "Mail"),
            ("destination", "email"),
            ("cadence", "daily"),
            ("time", "09:00"),
            ("scope", "all"),
            ("kind", "decision"),
        ];
        browser_request(
            &push_only,
            "/account/notifications",
            Some(&reader),
            Some(&push_only),
            Some(&fields),
        )
    };
    assert_eq!(code, 400);
    assert!(page.contains("Choose where the digest is sent"));
    // The instance has both, the account neither.
    let mut config = with_ntfy(notifications_config(true), false);
    config
        .ui_access
        .as_mut()
        .unwrap()
        .accounts
        .get_mut("reader")
        .unwrap()
        .email = None;
    let neither = reopen_with_ui(&w, config, UiConfig::new(false)).await;
    let reader = login_named_browser(&neither, "reader", UI_PASSWORD);
    let (_, _, page) = browser_request(&neither, "/account", Some(&reader), None, None);
    assert!(
        page.contains("sent by email or ntfy, but your account has no email address or ntfy topic")
    );
    assert!(!page.contains("Add subscription"));
    assert!(page.contains("Not sent: your account has no ntfy topic.</p>"));
    // Its edit form explains once and offers nothing to save.
    let (_, _, page) = browser_request(&neither, &edit, Some(&reader), None, None);
    assert_eq!(page.matches("destination-gone").count(), 1, "{page}");
    assert!(page.contains("This subscription sends to ntfy, which is not available now: your account has no ntfy topic. No other destination is set up for your account, so it cannot be sent."));
    assert!(!page.contains("No destination is set up for your account."));
    assert!(!page.contains("Save subscription"));
}

#[tokio::test(flavor = "multi_thread")]
async fn account_notifications_offer_weekly_immediate_digests_and_reminders() {
    use artidezi_store::model::DigestCadence;
    let w = world_configured_with(
        Some(UiConfig::new(false)),
        Duration::from_secs(60),
        notifications_config(true),
        |_| {},
    )
    .await;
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
    let base = &w.base_url;
    let reader = login_named_browser(base, "reader", UI_PASSWORD);
    let (_, _, page) =
        browser_request(base, "/account?subscription=new", Some(&reader), None, None);
    let csrf = page_csrf(&page);
    // Each cadence is a radio button with its own fields; daily is preselected, reminders off.
    assert!(page.contains(r#"<input type="radio" name="cadence" value="daily" checked>"#));
    assert!(page.contains(r#"<input type="radio" name="cadence" value="weekly">"#));
    assert!(page.contains(r#"<input type="radio" name="cadence" value="immediate">"#));
    assert!(page.contains("As soon as something new appears"));
    assert!(page.contains("Meant for “Needs a decision”, “From people” and “System”"));
    assert!(page.contains(r#"<option value="1" selected>Mondays</option>"#));
    assert!(page.contains(r#"name="weekly_time" value="09:00""#));
    assert!(page.contains(r#"<option value="off" selected>Off</option>"#));
    assert!(page.contains(r#"<option value="30">After 30 quiet days</option>"#));
    assert!(page.contains("unless you turn on reminders for items still open"));
    assert!(page.contains("with the next scheduled digest once this long has passed without one"));
    assert!(!page.contains(r#"value="31""#));

    let save = |fields: &[(&str, &str)]| {
        browser_request(
            base,
            "/account/notifications",
            Some(&reader),
            Some(base),
            Some(fields),
        )
    };
    let weekly: Vec<(&str, &str)> = vec![
        ("csrf", &csrf),
        ("id", ""),
        ("version", "0"),
        ("name", "Weekly <roundup>"),
        ("cadence", "weekly"),
        ("time", "09:00"),
        ("weekday", "5"),
        ("weekly_time", "16:30"),
        ("scope", "all"),
        ("kind", "stuck"),
        ("reminder", "3"),
    ];
    let with = |key: &'static str, value: &'static str| -> Vec<(&str, &str)> {
        let mut fields: Vec<_> = weekly.iter().filter(|(k, _)| *k != key).copied().collect();
        fields.push((key, value));
        fields
    };
    for (fields, message) in [
        (with("weekday", "8"), "Choose a day of the week."),
        (with("weekday", ""), "Choose a day of the week."),
        (
            with("weekly_time", "7pm"),
            "Enter a time of day, such as 09:00.",
        ),
        (
            with("reminder", "31"),
            "Choose a reminder after 1 to 30 quiet days, or Off.",
        ),
        (
            with("reminder", "0"),
            "Choose a reminder after 1 to 30 quiet days, or Off.",
        ),
        (
            with("reminder", "<x>"),
            "Choose a reminder after 1 to 30 quiet days, or Off.",
        ),
    ] {
        let (code, _, page) = save(&fields);
        assert_eq!(code, 400, "{message}");
        assert!(
            page.contains(&format!(
                r#"<div class="form-error" role="alert" tabindex="-1" data-focus>{message}"#
            )),
            "{message}"
        );
        // The form keeps the chosen cadence and what was entered, escaped.
        assert!(page.contains(r#"value="weekly" checked"#), "{message}");
        assert!(page.contains("Weekly &lt;roundup&gt;"));
        assert!(!page.contains("<x>") && !page.contains("<roundup>"));
    }
    // Without the session's token nothing is saved.
    assert_eq!(save(&with("csrf", "wrong")).0, 403);

    // A new subscription posted without a destination, as forms did before there was a choice,
    // is sent by email.
    assert_eq!(save(&weekly).0, 303);
    let immediate: Vec<(&str, &str)> = vec![
        ("csrf", &csrf),
        ("id", ""),
        ("version", "0"),
        ("name", "Decisions"),
        ("cadence", "immediate"),
        // A scheduled time is not needed and an empty one is kept as the default.
        ("time", ""),
        ("weekday", "1"),
        ("weekly_time", "09:00"),
        ("scope", "all"),
        ("kind", "decision"),
        ("reminder", "off"),
    ];
    assert_eq!(save(&immediate).0, 303);

    let subscriptions = {
        let o = w.state.orchestrator.lock().unwrap();
        o.db.list_attention_subscriptions(Some("reader")).unwrap()
    };
    let (weekly_sub, immediate_sub) = (&subscriptions[0], &subscriptions[1]);
    assert_eq!(
        (
            weekly_sub.cadence,
            weekly_sub.weekday,
            weekly_sub.time.as_str(),
            weekly_sub.reminder_days
        ),
        (DigestCadence::Weekly, Some(5), "16:30", Some(3))
    );
    assert!(weekly_sub.next_run_at.is_some());
    assert_eq!(
        weekly_sub.destination,
        artidezi_store::model::DigestDestination::Email
    );
    assert_eq!(
        (
            immediate_sub.cadence,
            immediate_sub.weekday,
            immediate_sub.time.as_str(),
            immediate_sub.reminder_days,
            immediate_sub.next_run_at
        ),
        (DigestCadence::Immediate, None, "09:00", None, None)
    );

    let (_, _, page) = browser_request(base, "/account", Some(&reader), None, None);
    assert!(page.contains("Weekly, Fridays at 16:30"), "{page}");
    assert!(page.contains("Reminder after 3 quiet days"));
    assert!(page.contains(">Immediately</span>"));
    assert!(page.contains("No digest yet · Sends when something new appears"));

    // The edit form shows the stored choices.
    let (_, _, page) = browser_request(
        base,
        &format!("/account?subscription={}", weekly_sub.id),
        Some(&reader),
        None,
        None,
    );
    assert!(page.contains(r#"value="weekly" checked"#));
    assert!(page.contains(r#"<option value="5" selected>Fridays</option>"#));
    assert!(page.contains(r#"name="weekly_time" value="16:30""#));
    assert!(page.contains(r#"<option value="3" selected>After 3 quiet days</option>"#));
    for name in ["Daily time", "Weekly day", "Weekly time", "Reminders"] {
        assert!(page.contains(&format!(r#"aria-label="{name}""#)), "{name}");
    }

    // Switching to daily drops the weekday; a one-day reminder reads naturally.
    let version = weekly_sub.version.to_string();
    let mut daily: Vec<(&str, &str)> = weekly
        .iter()
        .filter(|(k, _)| !["id", "version", "cadence", "reminder"].contains(k))
        .copied()
        .collect();
    daily.extend([
        ("id", weekly_sub.id.as_str()),
        ("version", version.as_str()),
        ("cadence", "daily"),
        ("reminder", "1"),
        ("destination", "email"),
    ]);
    assert_eq!(save(&daily).0, 303);
    let (_, _, page) = browser_request(base, "/account", Some(&reader), None, None);
    assert!(page.contains("Daily at 09:00") && page.contains("Reminder after 1 quiet day"));
    let edited = {
        let o = w.state.orchestrator.lock().unwrap();
        o.db.get_attention_subscription(&weekly_sub.id)
            .unwrap()
            .unwrap()
    };
    assert_eq!((edited.weekday, edited.reminder_days), (None, Some(1)));

    // A sent reminder says so on its card.
    {
        let o = w.state.orchestrator.lock().unwrap();
        let now = Timestamp::now();
        let user = o.db.get_ui_user("reader").unwrap().unwrap();
        let id = o
            .db
            .enqueue_attention_digest(&edited, now, (None, Some("UTC")), "reader@example.com", now)
            .unwrap()
            .unwrap();
        let claim = artidezi_store::db::DigestClaim {
            subscription_version: edited.version,
            user_revision: user.revision,
            destination: "reader@example.com",
            items: 2,
            new_items: 0,
            reminder: true,
        };
        assert!(o.db.claim_attention_digest(&id, &claim).unwrap());
        assert!(o.db.attention_digest_sent(&id, &[], now).unwrap());
    }
    let (_, _, page) = browser_request(base, "/account", Some(&reader), None, None);
    assert!(page.contains("Last reminder sent"), "{page}");
    assert!(page.contains("(2 items)"));
}

#[tokio::test(flavor = "multi_thread")]
async fn account_notifications_manage_digest_subscriptions_without_javascript() {
    let w = world_configured_with(
        Some(UiConfig::new(false)),
        Duration::from_secs(60),
        notifications_config(true),
        |_| {},
    )
    .await;
    {
        let o = w.state.orchestrator.lock().unwrap();
        for user in [
            test_ui_user("owner", "Owner", true, BTreeMap::new()),
            test_ui_user(
                "reader",
                "Reader",
                false,
                BTreeMap::from([("roles".into(), UiGrant::Read)]),
            ),
        ] {
            o.db.create_ui_user(&user).unwrap();
        }
    }
    let base = &w.base_url;
    let reader = login_named_browser(base, "reader", UI_PASSWORD);
    let (code, _, page) = browser_request(base, "/account", Some(&reader), None, None);
    assert_eq!(code, 200);
    assert!(page.contains("<h2>Notifications</h2>"));
    assert!(
        page.contains("sent by email to <strong>reader@example.com</strong> (set by the operator)")
    );
    assert!(page.contains("No digests yet") && page.contains("Add a daily digest"));
    let csrf = page_csrf(&page);

    let (_, _, page) =
        browser_request(base, "/account?subscription=new", Some(&reader), None, None);
    assert!(page.contains("New subscription") && page.contains("Save subscription"));
    assert!(page.contains(r#"name="name" value="Daily""#));
    assert!(page.contains(r#"value="roles""#) && !page.contains(r#"value="other""#));
    assert!(
        !page.contains(r#"value="system""#),
        "System is for administrators"
    );

    let save = |cookie: &str, fields: &[(&str, &str)]| {
        browser_request(
            base,
            "/account/notifications",
            Some(cookie),
            Some(base),
            Some(fields),
        )
    };
    let valid: Vec<(&str, &str)> = vec![
        ("csrf", &csrf),
        ("id", ""),
        ("version", "0"),
        ("name", "<b>Mornings</b>"),
        ("cadence", "daily"),
        ("time", "07:30"),
        ("scope", "only"),
        ("project", "roles"),
        ("kind", "decision"),
        ("kind", "stuck"),
    ];
    let with = |key: &'static str, value: &'static str| -> Vec<(&str, &str)> {
        let mut fields: Vec<_> = valid.iter().filter(|(k, _)| *k != key).copied().collect();
        fields.push((key, value));
        fields
    };
    // Mutations need the session's CSRF token and the browser's Origin.
    assert_eq!(save(&reader, &with("csrf", "wrong")).0, 403);
    assert_eq!(
        browser_request(
            base,
            "/account/notifications",
            Some(&reader),
            None,
            Some(&valid)
        )
        .0,
        403
    );
    for (fields, message) in [
        (
            with("kind", "system"),
            "System items are for instance administrators.",
        ),
        (
            with("project", "other"),
            "Choose only projects you can read.",
        ),
        (with("time", "25:00"), "Enter a time of day, such as 09:00."),
        (with("name", "  "), "Enter a name of 1 to 80 characters."),
        (with("cadence", "hourly"), "Choose when the digest is sent."),
    ] {
        let (code, _, page) = save(&reader, &fields);
        assert_eq!(code, 400, "{message}");
        assert!(page.contains(message), "{message}: {page}");
        // The page lands on the form and its error is focused.
        assert!(page.contains(r#"action="/account/notifications#subscription-form""#));
        assert!(page.contains(&format!(
            r#"<div class="form-error" role="alert" tabindex="-1" data-focus>{message}"#
        )));
        // The form keeps what was entered, escaped.
        assert!(page.contains("&lt;b&gt;Mornings&lt;/b&gt;") || message.contains("name"));
    }
    let (code, headers, _) = save(&reader, &valid);
    assert_eq!(
        (code, headers["location"].to_str().unwrap()),
        (303, "/account#notifications")
    );
    let (_, _, page) = browser_request(base, "/account", Some(&reader), None, None);
    assert!(page.contains("&lt;b&gt;Mornings&lt;/b&gt;") && !page.contains("<b>Mornings"));
    assert!(page.contains("Daily at 07:30") && page.contains("Only roles"));
    assert!(page.contains("Needs a decision · Stuck"));
    assert!(page.contains("No digest yet · Next <time"));

    let subscription = {
        let o = w.state.orchestrator.lock().unwrap();
        o.db.list_attention_subscriptions(Some("reader")).unwrap()[0].clone()
    };
    assert_eq!(subscription.time, "07:30");
    assert_eq!(subscription.projects, ["roles"]);
    let version = subscription.version.to_string();
    let state = |cookie: &str, action: &'static str, version: &str, confirmed: bool| {
        let mut fields = vec![
            ("csrf", csrf.as_str()),
            ("id", subscription.id.as_str()),
            ("version", version),
            ("action", action),
        ];
        if confirmed {
            fields.push(("confirmed", "true"));
        }
        browser_request(
            base,
            "/account/notifications/state",
            Some(cookie),
            Some(base),
            Some(&fields),
        )
    };

    // Another user's subscription, even for an administrator, cannot be changed.
    let owner = login_named_browser(base, "owner", UI_PASSWORD);
    let (_, _, owner_page) = browser_request(base, "/account", Some(&owner), None, None);
    assert!(owner_page.contains("your account has no email address"));
    assert!(!owner_page.contains("Add a daily digest"));
    let owner_csrf = page_csrf(&owner_page);
    let (code, _, _) = browser_request(
        base,
        "/account/notifications/state",
        Some(&owner),
        Some(base),
        Some(&[
            ("csrf", &owner_csrf),
            ("id", &subscription.id),
            ("version", &version),
            ("action", "pause"),
        ]),
    );
    assert_eq!(code, 409);

    // Edit, with a stale version refused.
    let (_, _, page) = browser_request(
        base,
        &format!("/account?subscription={}", subscription.id),
        Some(&reader),
        None,
        None,
    );
    assert!(page.contains("Edit subscription") && page.contains(r#"value="07:30""#));
    let (code, _, _) = state(&reader, "pause", &version, false);
    assert_eq!(code, 303);
    let (_, _, page) = browser_request(base, "/account", Some(&reader), None, None);
    assert!(
        page.contains(r#"<span class="badge paused">Paused</span>"#) && page.contains("Resume")
    );
    let (code, _, page) = state(&reader, "resume", &version, false);
    assert_eq!(code, 409);
    assert!(page.contains("changed or was deleted in another window"));
    assert!(page.contains(
        r#"<div class="form-error" id="subscription-form" role="alert" tabindex="-1" data-focus>"#
    ));
    let version = (subscription.version + 1).to_string();
    assert_eq!(state(&reader, "resume", &version, false).0, 303);
    let version = (subscription.version + 2).to_string();

    // A failed digest shows on both pages, never through the failing channel.
    {
        let o = w.state.orchestrator.lock().unwrap();
        let current =
            o.db.get_attention_subscription(&subscription.id)
                .unwrap()
                .unwrap();
        let now = Timestamp::now();
        o.db.enqueue_attention_digest(
            &current,
            now,
            (current.next_run_at, Some("UTC")),
            "reader@example.com",
            now,
        )
        .unwrap();
        let batch = o.db.due_attention_digests(now).unwrap().remove(0);
        o.db.attention_digest_failed(&batch.id, "550 <mailbox> unavailable", None, now)
            .unwrap();
    }
    let (_, _, page) = browser_request(base, "/account", Some(&reader), None, None);
    assert!(
        page.contains("Last digest failed") && page.contains("550 &lt;mailbox&gt; unavailable")
    );
    let (_, _, page) = browser_request(base, "/attention", Some(&reader), None, None);
    assert!(page.contains("could not be sent: 550 &lt;mailbox&gt; unavailable"));

    // Without JavaScript, deleting asks for confirmation first.
    let (code, _, page) = state(&reader, "delete", &version, false);
    assert_eq!(code, 200);
    assert!(page.contains(
        r#"id="delete-subscription" role="alert"><h2 tabindex="-1" data-focus>Delete “&lt;b&gt;Mornings&lt;/b&gt;”?"#
    ));
    assert!(page.contains(r#"action="/account/notifications/state#delete-subscription""#));
    assert_eq!(state(&reader, "delete", &version, true).0, 303);
    let (_, _, page) = browser_request(base, "/account", Some(&reader), None, None);
    assert!(page.contains("No digests yet"));
    // Deleting it again, e.g. from a stale window, lands on the error at the same fragment.
    let (_, _, page) = state(&reader, "delete", &version, false);
    assert!(
        page.contains(r#"<span id="delete-subscription"></span><div class="form-error" id="subscription-form""#),
        "{page}"
    );

    // A subscription that cannot be delivered says so instead of a next run, on both pages.
    {
        use artidezi_store::model::{
            AttentionKind, DigestCadence, SubscriptionScope, SubscriptionSettings,
        };
        let o = w.state.orchestrator.lock().unwrap();
        let mut settings = SubscriptionSettings {
            destination: artidezi_store::model::DigestDestination::Email,
            name: "Evenings".into(),
            cadence: DigestCadence::Daily,
            time: "18:00".into(),
            weekday: None,
            scope: SubscriptionScope::All,
            projects: vec![],
            kinds: vec![AttentionKind::Decision],
            reminder_days: None,
            only_new: false,
        };
        let next =
            Some(Timestamp::now() + artidezi_contract::time::SignedDuration::from_secs(3_600));
        o.db.create_attention_subscription(
            "reader",
            &settings,
            (next, Some("UTC")),
            20,
            &[],
            Timestamp::now(),
        )
        .unwrap();
        settings.name = "Owner".into();
        o.db.create_attention_subscription(
            "owner",
            &settings,
            (next, Some("UTC")),
            20,
            &[],
            Timestamp::now(),
        )
        .unwrap();
    }
    let (_, _, page) = browser_request(base, "/account", Some(&owner), None, None);
    assert!(page.contains("Not sent: your account has no email address.</p>"));
    assert!(!page.contains("Next <time"));
    let (_, _, page) = browser_request(base, "/attention", Some(&owner), None, None);
    assert!(page.contains("Digests are not sent: your account has no email address."));

    // Without SMTP settings, the section says the feature is off.
    let off = reopen_with_ui(&w, notifications_config(false), UiConfig::new(false)).await;
    let reader = login_named_browser(&off, "reader", UI_PASSWORD);
    let (_, _, page) = browser_request(&off, "/account", Some(&reader), None, None);
    assert!(page.contains("Digests are not set up on this instance"));
    assert!(!page.contains("Add a daily digest"));
    assert!(page.contains("Not sent: email is not set up on this instance.</p>"));
    assert!(!page.contains("Next <time"));
    let (_, _, page) = browser_request(&off, "/attention", Some(&reader), None, None);
    assert!(page.contains("Digests are not sent: email is not set up on this instance."));
}

/// Records test digests, or refuses them while `refuse` is set.
#[derive(Default)]
struct TestTransport {
    sent: std::sync::Mutex<Vec<artidezi_orchestrator::digests::DigestMessage>>,
    refuse: std::sync::atomic::AtomicBool,
}

impl artidezi_orchestrator::digests::Transport for TestTransport {
    fn send(
        &self,
        message: &artidezi_orchestrator::digests::DigestMessage,
    ) -> Result<(), artidezi_orchestrator::digests::SendError> {
        if self.refuse.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(artidezi_orchestrator::digests::SendError {
                message: "550 <mailbox> unavailable".into(),
                permanent: true,
            });
        }
        self.sent.lock().unwrap().push(message.clone());
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn send_test_delivers_a_marked_digest_now_and_is_rate_limited() {
    use artidezi_orchestrator::digests::DigestMessage;
    use artidezi_store::model::{AttentionKind, SubscriptionScope, SubscriptionSettings};
    let transport = Arc::new(TestTransport::default());
    let w = world_configured_with(
        Some(UiConfig::new(false).with_transport(Some(transport.clone()))),
        Duration::from_secs(60),
        notifications_config(true),
        |_| {},
    )
    .await;
    let settings = SubscriptionSettings {
        destination: artidezi_store::model::DigestDestination::Email,
        name: "Daily".into(),
        cadence: artidezi_store::model::DigestCadence::Daily,
        time: "09:00".into(),
        weekday: None,
        scope: SubscriptionScope::All,
        projects: vec![],
        kinds: vec![AttentionKind::Decision],
        reminder_days: None,
        only_new: false,
    };
    let (reader_sub, owner_sub) = {
        let o = w.state.orchestrator.lock().unwrap();
        for user in [
            test_ui_user("owner", "Owner", true, BTreeMap::new()),
            test_ui_user(
                "reader",
                "Reader",
                false,
                BTreeMap::from([("roles".into(), UiGrant::Read)]),
            ),
        ] {
            o.db.create_ui_user(&user).unwrap();
        }
        let create = |user: &str| {
            o.db.create_attention_subscription(
                user,
                &settings,
                (None, None),
                20,
                &[],
                Timestamp::now(),
            )
            .unwrap()
            .unwrap()
        };
        (create("reader"), create("owner"))
    };
    let base = &w.base_url;
    let reader = login_named_browser(base, "reader", UI_PASSWORD);
    let (_, _, page) = browser_request(base, "/account", Some(&reader), None, None);
    assert!(page.contains(&format!(
        r#"action="/account/notifications/test#subscription-{reader_sub}""#
    )));
    let csrf = page_csrf(&page);
    let test = |cookie: &str, csrf: &str, id: &str| {
        browser_request(
            base,
            "/account/notifications/test",
            Some(cookie),
            Some(base),
            Some(&[("csrf", csrf), ("id", id)]),
        )
    };
    assert_eq!(test(&reader, "wrong", &reader_sub).0, 403);
    // Someone else's subscription cannot be tested.
    let (code, _, page) = test(&reader, &csrf, &owner_sub);
    assert_eq!(code, 409);
    assert!(page.contains("changed or was deleted in another window"));

    let (code, _, page) = test(&reader, &csrf, &reader_sub);
    assert_eq!(code, 200, "{page}");
    assert!(page.contains(
        "Test sent to reader@example.com. It changes nothing: the next digest is sent as usual."
    ));
    {
        let sent = transport.sent.lock().unwrap();
        let DigestMessage::Email(email) = &sent[0] else {
            panic!("expected an email");
        };
        assert_eq!(email.to, "reader@example.com");
        assert!(
            email.subject.starts_with("[Test] nothing open"),
            "{}",
            email.subject
        );
    }
    // Nothing about the real digests changed.
    {
        let o = w.state.orchestrator.lock().unwrap();
        let sub =
            o.db.get_attention_subscription(&reader_sub)
                .unwrap()
                .unwrap();
        assert_eq!((sub.last_sent_at, sub.last_error.as_deref()), (None, None));
        assert!(
            o.db.list_attention_digests("reader", 10)
                .unwrap()
                .is_empty()
        );
    }

    // One test a minute per subscription.
    let (code, _, page) = test(&reader, &csrf, &reader_sub);
    assert_eq!(code, 429);
    assert!(
        page.contains(
            "A test was tried less than a minute ago. Wait a minute before trying again."
        )
    );
    assert_eq!(transport.sent.lock().unwrap().len(), 1);

    // A refusal is shown with the server's reply, escaped, and is not recorded as a failure.
    let second = {
        let o = w.state.orchestrator.lock().unwrap();
        o.db.create_attention_subscription(
            "reader",
            &settings,
            (None, None),
            20,
            &[],
            Timestamp::now(),
        )
        .unwrap()
        .unwrap()
    };
    transport
        .refuse
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (code, _, page) = test(&reader, &csrf, &second);
    assert_eq!(code, 502);
    assert!(page.contains("The test could not be sent: 550 &lt;mailbox&gt; unavailable"));
    {
        let o = w.state.orchestrator.lock().unwrap();
        let sub = o.db.get_attention_subscription(&second).unwrap().unwrap();
        assert_eq!(sub.last_error, None);
    }

    // A destination the account does not have cannot be tested, and the button says so.
    let owner = login_named_browser(base, "owner", UI_PASSWORD);
    let (_, _, page) = browser_request(base, "/account", Some(&owner), None, None);
    assert!(page.contains(r#"disabled title="This subscription cannot be sent now">"#));
    let (code, _, page) = test(&owner, &page_csrf(&page), &owner_sub);
    assert_eq!(code, 409);
    assert!(page.contains("Cannot send a test: your account has no email address."));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_digest_of_only_new_items_has_no_reminders_and_starts_from_what_is_open() {
    use artidezi_store::model::{
        AttentionDetails, AttentionKind, AttentionObservation, AttentionSeverity,
    };
    let w = world_configured_with(
        Some(UiConfig::new(false)),
        Duration::from_secs(60),
        notifications_config(true),
        |_| {},
    )
    .await;
    {
        let o = w.state.orchestrator.lock().unwrap();
        o.db.create_ui_user(&test_ui_user(
            "reader",
            "Reader",
            false,
            BTreeMap::from([("roles".into(), UiGrant::Read)]),
        ))
        .unwrap();
        o.db.apply_attention(
            &[AttentionObservation {
                subject: "people:roles/role#7".into(),
                project: Some("roles".into()),
                kind: AttentionKind::People,
                severity: AttentionSeverity::Action,
                reason: "backlog".into(),
                since: Timestamp::now() - SignedDuration::from_secs(7_200),
                grace_seconds: 0,
                details: AttentionDetails {
                    label: "org/role #7".into(),
                    ..Default::default()
                },
            }],
            Timestamp::now(),
        )
        .unwrap();
    }
    let base = &w.base_url;
    let reader = login_named_browser(base, "reader", UI_PASSWORD);
    let (_, _, page) =
        browser_request(base, "/account?subscription=new", Some(&reader), None, None);
    assert!(page.contains(
        r#"<input type="checkbox" name="only_new" value="on"> List only what’s new or changed"#
    ));
    assert!(page.contains("Leave out items already sent that haven’t changed. Items already open when you turn this on or add projects or kinds aren’t sent; the Attention page lists everything open."));
    assert!(page.contains(r#"class="field-help reminder-off""#));
    let csrf = page_csrf(&page);
    let mut fields = vec![
        ("csrf", csrf.as_str()),
        ("id", ""),
        ("version", "0"),
        ("name", "People"),
        ("destination", "email"),
        ("cadence", "daily"),
        ("time", "09:00"),
        ("scope", "all"),
        ("kind", "people"),
        ("only_new", "on"),
        // Hidden by the form, and dropped if posted anyway.
        ("reminder", "7"),
    ];
    let (code, _, _) = browser_request(
        base,
        "/account/notifications",
        Some(&reader),
        Some(base),
        Some(&fields),
    );
    assert_eq!(code, 303);
    let subscription = {
        let o = w.state.orchestrator.lock().unwrap();
        let subscription = o.db.list_attention_subscriptions(Some("reader")).unwrap()[0].clone();
        // What was open when it was saved counts as sent.
        let recorded = o.db.attention_deliveries(&subscription.id).unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].subject, "people:roles/role#7");
        subscription
    };
    assert!(subscription.only_new);
    assert_eq!(subscription.reminder_days, None);
    let (_, _, page) = browser_request(base, "/account", Some(&reader), None, None);
    assert!(page.contains("Only new or changed</span>"), "{page}");
    let (_, _, page) = browser_request(
        base,
        &format!("/account?subscription={}", subscription.id),
        Some(&reader),
        None,
        None,
    );
    assert!(page.contains(r#"name="only_new" value="on" checked>"#));
    assert!(page.contains(r#"<option value="off" selected>Off</option>"#));

    // Turned off, the subscription lists everything again and may remind.
    let version = subscription.version.to_string();
    fields.retain(|(key, _)| !matches!(*key, "only_new" | "id" | "version"));
    fields.push(("id", &subscription.id));
    fields.push(("version", &version));
    let (code, _, _) = browser_request(
        base,
        "/account/notifications",
        Some(&reader),
        Some(base),
        Some(&fields),
    );
    assert_eq!(code, 303);
    let edited = {
        let o = w.state.orchestrator.lock().unwrap();
        o.db.get_attention_subscription(&subscription.id)
            .unwrap()
            .unwrap()
    };
    assert!(!edited.only_new);
    assert_eq!(edited.reminder_days, Some(7));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn attention_lists_people_on_their_own_tab_and_subscriptions_opt_in_to_them() {
    use artidezi_store::model::{
        AttentionDetails, AttentionKind, AttentionObservation, AttentionSeverity,
        SubscriptionScope, SubscriptionSettings,
    };
    let mut config = notifications_config(true);
    let mut hidden = config.projects["roles"].clone();
    hidden.description = "Hidden project".into();
    config.projects.insert("other".into(), hidden);
    let w = world_configured_with(
        Some(UiConfig::new(false)),
        Duration::from_secs(60),
        config,
        |_| {},
    )
    .await;
    let observed =
        |subject: &str, project: &str, kind, reason: &str, title: &str| AttentionObservation {
            subject: subject.into(),
            project: Some(project.into()),
            kind,
            severity: AttentionSeverity::Action,
            reason: reason.into(),
            since: Timestamp::now() - SignedDuration::from_secs(7_200),
            grace_seconds: 0,
            details: AttentionDetails {
                label: "org/role #7".into(),
                untrusted_title: title.into(),
                forge_url: Some("https://code.example.org/org/role/issues/7".into()),
                forge_issue: true,
                ..Default::default()
            },
        };
    {
        let o = w.state.orchestrator.lock().unwrap();
        o.db.create_ui_user(&test_ui_user(
            "reader",
            "Reader",
            false,
            BTreeMap::from([("roles".into(), UiGrant::Read)]),
        ))
        .unwrap();
        o.db.apply_attention(
            &[
                observed(
                    "people:roles/role#7",
                    "roles",
                    AttentionKind::People,
                    "new_issue",
                    "<b>Crash</b> on start",
                ),
                observed(
                    "people:other/role#8",
                    "other",
                    AttentionKind::People,
                    "new_issue",
                    "Hidden issue",
                ),
                observed(
                    "renovate:roles/role:config",
                    "roles",
                    AttentionKind::Stuck,
                    "renovate_config_error",
                    "",
                ),
                observed(
                    "renovate:roles/role:run",
                    "roles",
                    AttentionKind::Stuck,
                    "renovate_stale",
                    "",
                ),
            ],
            Timestamp::now(),
        )
        .unwrap();
        // A subscription from before this kind existed keeps what it chose.
        o.db.create_attention_subscription(
            "reader",
            &SubscriptionSettings {
                destination: artidezi_store::model::DigestDestination::Email,
                name: "Earlier".into(),
                cadence: artidezi_store::model::DigestCadence::Daily,
                time: "09:00".into(),
                weekday: None,
                scope: SubscriptionScope::All,
                projects: vec![],
                kinds: vec![AttentionKind::Decision, AttentionKind::Stuck],
                reminder_days: None,
                only_new: false,
            },
            (None, None),
            10,
            &[],
            Timestamp::now(),
        )
        .unwrap();
    }
    let base = &w.base_url;
    let reader = login_named_browser(base, "reader", UI_PASSWORD);
    let (_, _, page) = browser_request(base, "/attention", Some(&reader), None, None);
    let tabs: Vec<&str> = page
        .split("href=\"/attention?tab=")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap())
        .collect();
    assert_eq!(tabs, ["decision", "people", "stuck", "snoozed"]);
    assert!(
        page.contains("From people<span class=\"filter-count nonzero people\">1</span>"),
        "{page}"
    );

    let (_, _, page) = browser_request(base, "/attention?tab=people", Some(&reader), None, None);
    assert!(page.contains(r#"<span class="status attention-pill people">New issue</span>"#));
    // The forge page is the link, opened without a referrer; the title stays untrusted text.
    assert!(page.contains(r#"<a class="text-link attention-link forge-link" href="https://code.example.org/org/role/issues/7" target="_blank" rel="noopener noreferrer" title="Open on the forge"><svg class="icon forge-icon""#));
    assert!(page.contains(r#"<span>org/role #7</span><svg class="icon external-icon""#));
    // An issue shows the issue icon, not the pull request's.
    assert!(page.contains(r#"<circle cx="12" cy="12" r="4.5"/><circle cx="12" cy="12" r="1"/></svg><span>org/role #7</span>"#));
    assert!(!page.contains(r#"<path d="M8 9.5v5"#));
    assert!(page.contains("&lt;b&gt;Crash&lt;/b&gt; on start"));
    assert!(!page.contains("Hidden issue"), "grants apply");
    let (_, _, page) = browser_request(base, "/attention?tab=stuck", Some(&reader), None, None);
    assert!(page.contains("Renovate config error"));
    // Inactivity is all observation can see; the pill does not claim that Renovate stopped.
    assert!(page.contains("No recent Renovate activity"));

    // Snoozing works like for every other item and returns to the tab.
    let csrf = page_csrf(&page);
    let (code, headers, _) = browser_request(
        base,
        "/attention/snooze",
        Some(&reader),
        Some(base),
        Some(&[
            ("csrf", csrf.as_str()),
            ("subject", "people:roles/role#7"),
            ("episode", "1"),
            ("revision", "1"),
            ("duration", "1d"),
            ("tab", "people"),
        ]),
    );
    assert_eq!(
        (code, headers["location"].to_str().unwrap()),
        (303, "/attention?tab=people")
    );
    let (_, _, page) = browser_request(base, "/attention?tab=people", Some(&reader), None, None);
    assert!(page.contains("Nothing from people"));
    assert!(!page.contains("Snooze all for 7 days"));

    // The form offers the kind; the suggested daily digest includes it, earlier ones do not.
    let (_, _, page) =
        browser_request(base, "/account?subscription=new", Some(&reader), None, None);
    assert!(
        page.contains(r#"<input type="checkbox" name="kind" value="people" checked> From people"#),
        "{page}"
    );
    let (_, _, page) = browser_request(base, "/account", Some(&reader), None, None);
    assert!(page.contains("Needs a decision · Stuck"), "{page}");
}

#[tokio::test(flavor = "multi_thread")]
async fn attention_bulk_snooze_acts_only_on_shown_people_revisions() {
    use artidezi_store::model::{
        AttentionDetails, AttentionKind, AttentionObservation, AttentionSeverity,
    };

    let mut config = artidezi_config::parse(CONFIG).unwrap();
    for project in ["apps", "hidden"] {
        config
            .projects
            .insert(project.into(), config.projects["roles"].clone());
    }
    let now = Timestamp::now();
    let observed = |subject: &str, project: &str, kind, grace_seconds| AttentionObservation {
        subject: subject.into(),
        project: Some(project.into()),
        kind,
        severity: AttentionSeverity::Action,
        reason: "new_issue".into(),
        since: now,
        grace_seconds,
        details: AttentionDetails {
            label: subject.into(),
            ..Default::default()
        },
    };
    let people = AttentionKind::People;
    let mut items = vec![
        observed("people:role", "roles", people, 0),
        observed("people:app", "apps", people, 0),
        observed("people:changed", "roles", people, 0),
        observed("people:hidden", "hidden", people, 0),
        observed("people:timed", "roles", people, 0),
        observed("people:grace", "roles", people, 3600),
        observed("stuck:role", "roles", AttentionKind::Stuck, 0),
    ];
    let w = world_configured_with(
        Some(UiConfig::new(false)),
        Duration::from_secs(60),
        config,
        |o| {
            o.db.create_ui_user(&test_ui_user(
                "reader",
                "Reader",
                false,
                BTreeMap::from([
                    ("roles".into(), UiGrant::Read),
                    ("apps".into(), UiGrant::Read),
                    ("hidden".into(), UiGrant::Read),
                ]),
            ))
            .unwrap();
            o.db.apply_attention(&items, now).unwrap();
        },
    )
    .await;
    let base = &w.base_url;
    let reader = login_named_browser(base, "reader", UI_PASSWORD);
    let admin = login_named_browser(base, "test-admin", UI_PASSWORD);
    let (_, _, page) = browser_request(base, "/attention?tab=people", Some(&reader), None, None);
    assert!(
        page.contains("Snooze all for 7 days")
            && page.contains("Snooze the 5 items shown across projects you can read")
    );
    let keys: Vec<_> = page
        .split(r#"name="item" value=""#)
        .skip(1)
        .map(|field| field.split_once('"').unwrap().0)
        .collect();
    assert_eq!(keys.len(), 5);
    let csrf = page_csrf(&page);
    let post = |csrf, duration, confirmed| {
        let form: Vec<_> = [
            ("csrf", csrf),
            ("duration", duration),
            ("confirmed", confirmed),
        ]
        .into_iter()
        .chain(keys.iter().copied().map(|key| ("item", key)))
        // Supplied keys cannot bypass the current tab's visibility or grace period.
        .chain(["1:1:people:grace", "1:1:stuck:role"].map(|key| ("item", key)))
        .collect();
        browser_request(
            base,
            "/attention/snooze-all-people",
            Some(&reader),
            Some(base),
            Some(&form),
        )
    };
    assert_eq!(post("wrong", "change", "true").0, 403);
    assert_eq!(post(&csrf, "forever", "true").0, 400);
    let (status, _, confirmation) = post(&csrf, "7d", "");
    assert_eq!(status, 200);
    assert!(confirmation.contains("Snooze all From people items?"));
    assert!(confirmation.contains(r#"name="duration" value="7d""#));
    {
        let mut o = w.state.orchestrator.lock().unwrap();
        let mut user = o.db.get_ui_user("reader").unwrap().unwrap();
        user.grants.remove("hidden");
        assert!(o.db.update_ui_user(&user).unwrap());
        items[2].reason = "changes_requested".into();
        items.push(observed("people:new", "roles", people, 0));
        o.db.apply_attention(&items, now).unwrap();
        let expired = now - SignedDuration::from_secs(60);
        assert!(
            o.db.snooze_attention("reader", "people:role", 1, 1, Some(expired), expired)
                .unwrap()
        );
        // A timed snooze applied in another tab after the People page loaded wins.
        let until = now + SignedDuration::from_secs(3600);
        assert!(
            o.db.snooze_attention("reader", "people:timed", 1, 1, Some(until), now)
                .unwrap()
        );
    }
    let (status, headers, _) = post(&csrf, "change", "true");
    assert_eq!(status, 303);
    assert_eq!(headers["location"], "/attention?tab=people");
    assert_eq!(post(&csrf, "change", "true").0, 303);
    {
        let o = w.state.orchestrator.lock().unwrap();
        let records = o.db.list_attention_snoozes("reader").unwrap();
        let until: BTreeMap<_, _> = records
            .iter()
            .map(|s| (s.subject.as_str(), s.until))
            .collect();
        assert_eq!(until.len(), 3);
        assert_eq!(until["people:role"], None);
        assert_eq!(until["people:app"], None);
        assert!(until["people:timed"].is_some());
        assert!(
            o.db.list_attention_snoozes("test-admin")
                .unwrap()
                .is_empty()
        );
    }
    let (_, _, page) = browser_request(base, "/attention?tab=people", Some(&admin), None, None);
    assert!(page.contains("people:role") && page.contains("people:app"));
    let (_, _, page) = browser_request(base, "/attention?tab=people", Some(&reader), None, None);
    assert!(page.contains("people:new") && page.contains("people:changed"));
    assert!(!page.contains("people:role") && !page.contains("people:app"));
    let (_, _, page) = browser_request(base, "/attention?tab=stuck", Some(&reader), None, None);
    assert!(page.contains("stuck:role") && !page.contains("Snooze all for 7 days"));
    let (_, _, page) = browser_request(base, "/attention?tab=snoozed", Some(&reader), None, None);
    assert!(page.contains("people:role") && page.contains("Snoozed until it changes"));
    let (status, _, _) = browser_request(
        base,
        "/attention/unsnooze",
        Some(&reader),
        Some(base),
        Some(&[
            ("csrf", &page_csrf(&page)),
            ("subject", "people:role"),
            ("episode", "1"),
            ("tab", "snoozed"),
        ]),
    );
    assert_eq!(status, 303);
    {
        let o = w.state.orchestrator.lock().unwrap();
        items[1].reason = "reopened".into();
        o.db.apply_attention(&items, now).unwrap();
    }
    let (_, _, page) = browser_request(base, "/attention?tab=people", Some(&reader), None, None);
    assert!(page.contains("people:role") && page.contains("people:app"));

    let before = Timestamp::now();
    assert_eq!(post(&csrf, "7d", "true").0, 303);
    let after = Timestamp::now();
    let o = w.state.orchestrator.lock().unwrap();
    let records = o.db.list_attention_snoozes("reader").unwrap();
    let until = records
        .iter()
        .find(|s| s.subject == "people:role")
        .unwrap()
        .until
        .unwrap();
    let duration = SignedDuration::from_secs(7 * 86_400);
    assert!(until >= before + duration && until <= after + duration);
    assert!(!records.iter().any(|s| s.subject == "people:app"));
}

#[tokio::test(flavor = "multi_thread")]
async fn coverage_preview_reports_what_each_user_can_stop_watching() {
    use artidezi_store::db::SignalUpdate;
    use artidezi_store::model::{
        AttentionKind, DigestCadence, ObservedRepository, RenovateHealth, SignalStatus,
        SubscriptionScope, SubscriptionSettings,
    };
    let mut config = notifications_config(true);
    let roles = config.projects.get_mut("roles").unwrap();
    let mut docs = roles.repositories["role"].clone();
    docs.remote = "org/docs".into();
    roles.repositories.insert("docs".into(), docs);
    roles.pull_requests = Some(
        serde_json::from_value(serde_json::json!({
            "poll_interval_seconds": 60,
            "settle_seconds": 0,
            "max_runs_per_pull_request": 2,
            "max_active_tasks": 1,
            "repositories": ["role"],
            "handlers": [{
                "id": "renovate",
                "authors": ["renovate"],
                "action": "assess",
                "mode": "publish",
                "require_successful_checks": false,
                "instructions": "Assess the update."
            }]
        }))
        .unwrap(),
    );
    let mut hidden = config.projects["roles"].clone();
    hidden.description = "Hidden project".into();
    hidden.repositories.get_mut("role").unwrap().remote = "org/secret-repo".into();
    config.projects.insert("other".into(), hidden);
    let w = world_configured_with(
        Some(UiConfig::new(false)),
        Duration::from_secs(60),
        config,
        |_| {},
    )
    .await;
    let settings = |kinds: Vec<AttentionKind>, scope, projects: Vec<String>| SubscriptionSettings {
        destination: artidezi_store::model::DigestDestination::Email,
        name: "<b>Daily</b>".into(),
        cadence: DigestCadence::Daily,
        time: "09:00".into(),
        weekday: None,
        scope,
        projects,
        kinds,
        reminder_days: None,
        only_new: false,
    };
    {
        let o = w.state.orchestrator.lock().unwrap();
        for user in [
            test_ui_user("owner", "Owner", true, BTreeMap::new()),
            test_ui_user(
                "reader",
                "Reader",
                false,
                BTreeMap::from([("roles".into(), UiGrant::Read)]),
            ),
        ] {
            o.db.create_ui_user(&user).unwrap();
        }
        let now = Timestamp::now();
        for remote in ["org/role", "org/secret-repo"] {
            let key = format!("fake/{remote}");
            o.db.save_observation(
                &ObservedRepository {
                    key: key.clone(),
                    forge: "fake".into(),
                    remote: remote.into(),
                    enrolled_at: Some(now),
                    next_at: now,
                    threads_watermark: None,
                    threads_listed_at: None,
                    comments_watermark: None,
                    last_full_at: Some(now),
                    renovate_checked_at: Some(now),
                    renovate: RenovateHealth {
                        dashboard: Some(3),
                        ..RenovateHealth::default()
                    },
                    unlisted_comments: BTreeMap::new(),
                    people_enrolled_at: Some(now),
                },
                &[],
                &["threads", "comments", "reviews", "targets", "renovate"]
                    .map(|signal| SignalUpdate::new(signal, SignalStatus::Current, None)),
                now,
            )
            .unwrap();
        }
        for user in ["reader", "owner"] {
            o.db.create_attention_subscription(
                user,
                &settings(
                    vec![AttentionKind::Decision, AttentionKind::Stuck],
                    SubscriptionScope::All,
                    vec![],
                ),
                (None, None),
                10,
                &[],
                now,
            )
            .unwrap();
        }
    }
    let base = &w.base_url;
    let (code, headers, _) = browser_request(base, "/account/coverage", None, None, None);
    assert_eq!(
        (code, headers["location"].to_str().unwrap()),
        (303, "/login")
    );

    let reader = login_named_browser(base, "reader", UI_PASSWORD);
    let (_, _, account) = browser_request(base, "/account", Some(&reader), None, None);
    assert!(account.contains(r#"href="/account/coverage""#), "{account}");
    assert!(account.contains("What can I stop watching?"));

    let (code, _, page) = browser_request(base, "/account/coverage", Some(&reader), None, None);
    assert_eq!(code, 200);
    // The breadcrumb leads back to the account; the intro says who unwatches and what digests
    // leave out on purpose.
    assert!(page.contains(r#"<a href="/account">Account</a>"#));
    assert!(
        page.contains("<h1>What can I stop watching?</h1>"),
        "{page}"
    );
    assert!(page.contains("Unwatching is your own choice, made on the forge"));
    assert!(page.contains("conversations someone already answered"));
    for heading in [
        "Repository",
        "Decisions &amp; stuck",
        "From people",
        "Renovate",
        "Your digests",
        "Verdict",
    ] {
        assert!(
            page.contains(&format!(r#"<th scope="col">{heading}</th>"#)),
            "{heading}"
        );
    }
    // Grants apply: only the readable project's repositories are listed.
    assert!(!page.contains("org/secret-repo"), "grants apply");
    assert!(!page.contains("Hidden project"));
    let row = |page: &str, remote: &str| -> String {
        let start = page
            .find(&format!("<span>{remote}</span>"))
            .unwrap_or_else(|| panic!("{remote} listed: {page}"));
        let start = page[..start].rfind("<tr ").unwrap();
        let end = start + page[start..].find("</tr>").unwrap();
        page[start..end].to_owned()
    };
    let role = row(&page, "org/role");
    // Every cell names its column for the stacked mobile layout.
    for label in [
        "Repository",
        "Decisions &amp; stuck",
        "From people",
        "Renovate",
        "Your digests",
        "Verdict",
    ] {
        assert!(
            role.contains(&format!(r#"data-label="{label}""#)),
            "{label}: {role}"
        );
    }
    assert!(role.contains(r#"<span class="coverage-state covered">Assessed</span>"#));
    assert!(role.contains("Dashboard #3"));
    assert!(role.contains("Add “From people” to a digest"), "{role}");
    assert!(role.contains("Missing: From people"));
    // The subscription's name is escaped, and the fix opens its form.
    assert!(role.contains("&lt;b&gt;Daily&lt;/b&gt;"));
    assert!(!role.contains("<b>Daily</b>"));
    assert!(
        role.contains(r#"#subscription-form">Edit “&lt;b&gt;Daily&lt;/b&gt;”</a>"#),
        "{role}"
    );
    // The repository opens on the forge, where it is unwatched.
    assert!(role.contains(
        r#"href="http://fake.invalid/org/role" target="_blank" rel="noopener noreferrer""#
    ));
    let docs = row(&page, "org/docs");
    assert!(docs.contains("Keep watching: not observed"), "{docs}");
    assert!(docs.contains(r#"href="/projects?q=roles">Project settings</a>"#));

    // With every kind in the digest the observed repository is safe; the other still is not.
    {
        let o = w.state.orchestrator.lock().unwrap();
        let subscription =
            o.db.list_attention_subscriptions(Some("reader"))
                .unwrap()
                .remove(0);
        o.db.update_attention_subscription(
            "reader",
            &subscription.id,
            subscription.version,
            &settings(
                vec![
                    AttentionKind::Decision,
                    AttentionKind::People,
                    AttentionKind::Stuck,
                ],
                SubscriptionScope::All,
                vec![],
            ),
            (None, None),
            &[],
            Timestamp::now(),
        )
        .unwrap();
    }
    let (_, _, page) = browser_request(base, "/account/coverage", Some(&reader), None, None);
    let role = row(&page, "org/role");
    assert!(
        role.contains(r#"<tr class="coverage-row verdict-safe">"#),
        "{role}"
    );
    assert!(role.contains("Safe to unwatch"));
    assert!(
        role.contains(
            "Your digests cover decisions and stuck work, unresolved activity from people and \
             Renovate problems here."
        ),
        "{role}"
    );
    assert!(row(&page, "org/docs").contains("Keep watching"));
    assert!(
        page.contains("<dt>Safe to unwatch</dt><dd>1</dd>"),
        "{page}"
    );

    // An open pull request still assessed in a dry run from before the handler published gives
    // no item, so the repository needs watching until it is evaluated again.
    {
        use artidezi_store::model::{
            Task, TaskKind, TaskRepository, TaskState, TrackedPullRequest,
        };
        let mut o = w.state.orchestrator.lock().unwrap();
        let now = Timestamp::now();
        let task = Task {
            id: "tsk_coverage_dry_run".into(),
            number: 0,
            project: "roles".into(),
            kind: TaskKind::PullRequest,
            created_at: now,
            updated_at: now,
            created_by: "discovery".into(),
            instructions: "Assess the update.".into(),
            delivery_mode: artidezi_config::model::DeliveryMode::Shadow,
            agent_profile: "fake".into(),
            policy_snapshot: "{}".into(),
            policy_digest: "0".repeat(64),
            state: TaskState::Done,
            repositories: vec![TaskRepository {
                repository_id: "role".into(),
                branch: "main".into(),
                base_commit: "0".repeat(40),
            }],
        };
        o.db.insert_task(&task).unwrap();
        o.db.save_pull_request_source(&TrackedPullRequest {
            id: "pr_coverage_dry_run".into(),
            project: "roles".into(),
            repository_id: "role".into(),
            forge: "fake".into(),
            remote: "org/role".into(),
            number: 5,
            url: "http://fake.invalid/org/role/pulls/5".into(),
            title: "Update library".into(),
            closed: false,
            handler_id: "renovate".into(),
            observed_head: "a".repeat(40),
            head_observed_at: now,
            last_task_id: Some(task.id.clone()),
            runs: 1,
            paused: false,
            hold: None,
            status: "Shadow assessment recorded; nothing was published".into(),
            follow_up: None,
            target_conflict: None,
            target_conflict_waived_head: None,
            reevaluations: Default::default(),
            queued_run_task_id: None,
        })
        .unwrap();
    }
    let (_, _, page) = browser_request(base, "/account/coverage", Some(&reader), None, None);
    let role = row(&page, "org/role");
    assert!(
        role.contains("Keep watching: assessments are a dry run"),
        "{role}"
    );
    assert!(
        role.contains(
            r#"href="/incoming-changes?project=roles&amp;q=org%2Frole">Incoming changes</a>"#
        ),
        "{role}"
    );

    // Leaving the project out of every digest is the user's choice.
    {
        let o = w.state.orchestrator.lock().unwrap();
        let subscription =
            o.db.list_attention_subscriptions(Some("reader"))
                .unwrap()
                .remove(0);
        o.db.update_attention_subscription(
            "reader",
            &subscription.id,
            subscription.version,
            &settings(
                vec![AttentionKind::Decision],
                SubscriptionScope::Except,
                vec!["roles".into()],
            ),
            (None, None),
            &[],
            Timestamp::now(),
        )
        .unwrap();
    }
    let (_, _, page) = browser_request(base, "/account/coverage", Some(&reader), None, None);
    assert!(row(&page, "org/role").contains("Your choice"));
    assert!(page.contains("<dt>Your choice</dt><dd>2</dd>"), "{page}");

    // An administrator reads every project; without an address their digests are not sent, and
    // System items, which they may subscribe to, never decide a row.
    let owner = login_named_browser(base, "owner", UI_PASSWORD);
    let (_, _, page) = browser_request(base, "/account/coverage", Some(&owner), None, None);
    let secret = row(&page, "org/secret-repo");
    assert!(
        secret.contains("Keep watching: digests are not sent"),
        "{secret}"
    );
    assert!(secret.contains("your account has no email address"));
    assert!(secret.contains(r#"href="/account#notifications">Notifications</a>"#));
}

/// Assessments of incoming changes in a project with improvements offer `improvements.json`.
fn enable_improvements(o: &mut Orchestrator) {
    use artidezi_config::model::{
        Improvements, PullRequestAction, PullRequestDiscovery, PullRequestHandler,
    };
    let project = o.config.projects.get_mut("roles").unwrap();
    project.pull_requests = Some(PullRequestDiscovery {
        app_sources: Default::default(),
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
            mode: Default::default(),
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
        level: artidezi_contract::improvements::ImprovementLevel::Important,
        max_open_fix_prs: 3,
        max_issues_per_review: 20,
        label: "artidezi-improvement".into(),
        report_repositories: vec![],
        instructions: String::new(),
    });
}

/// The reporting job's issue listings, which task preparation freezes into assessment jobs.
fn list_improvement_issues(o: &Orchestrator) {
    let errors = o
        .improvement_reporter()
        .refresh_issue_snapshots_at(Timestamp::now())
        .unwrap()
        .unwrap();
    assert!(errors.is_empty(), "{errors:?}");
}

fn open_update(w: &World) {
    let repo = w.forge.ensure_repository("org/role").unwrap();
    let main = repo.refname_to_id("refs/heads/main").unwrap();
    let update = seed(&repo, Some(main), "defaults.yml", "version: 2\n", "Update");
    repo.reference("refs/heads/main", main, true, "restore target")
        .unwrap();
    repo.reference("refs/heads/renovate/update", update, true, "update")
        .unwrap();
    w.forge
        .open_merge_request_as(
            "org/role",
            "renovate[bot]",
            &artidezi_forge::NewMergeRequest {
                title: "Update dependency".into(),
                body: "An upstream update".into(),
                source_branch: "renovate/update".into(),
                target_branch: "main".into(),
                draft: false,
            },
        )
        .unwrap();
}

const FINDINGS: &str = r#"{"schema_version": 1, "improvements": [{"kind": "new", "repository": "role",
 "title": "Drop the ignored legacy option", "what": "It has no effect.", "why": "It misleads.",
 "where": [{"path": "defaults.yml", "anchor": "legacy_option"}], "suggested_fix": "Remove it."}]}"#;

fn assessing_script(findings: Option<&str>) -> String {
    let mut script = String::from(
        "#!/bin/sh\nset -e\ntest -n \"$ARTIDEZI_IMPROVEMENTS_PATH\"\n\
         printf '%s' '{\"schema_version\":1,\"outcome\":\"approve_untouched\",\"summary\":\"Fine.\",\"repositories\":[{\"id\":\"role\",\"changed\":false}]}' > \"$ARTIDEZI_RESULT_PATH\"\n",
    );
    if let Some(findings) = findings {
        script.push_str(&format!(
            "cat > \"$ARTIDEZI_IMPROVEMENTS_PATH\" <<'JSON'\n{findings}\nJSON\n"
        ));
    }
    script
}

#[tokio::test(flavor = "multi_thread")]
async fn improvement_findings_are_offered_separately_and_stored_by_hash() {
    use sha2::Digest;
    let w = world_with_setup(None, enable_improvements).await;
    open_update(&w);
    let queued = {
        let mut o = w.state.orchestrator.lock().unwrap();
        list_improvement_issues(&o);
        o.scan_pull_requests(Some("roles"), true).unwrap().queued
    };
    assert_eq!(queued.len(), 1);

    let d = daemon_running(&w, "worker-secret", &assessing_script(Some(FINDINGS)));
    assert!(
        tokio::task::spawn_blocking(move || d.run_once())
            .await
            .unwrap()
            .unwrap()
    );
    let o = w.state.orchestrator.lock().unwrap();
    let task = o.db.get_task(&queued[0]).unwrap();
    let attempt = o.db.latest_attempt(&task.id).unwrap().unwrap();
    assert_eq!(attempt.state, artidezi_store::model::AttemptState::Valid);
    let job = o.load_job(&attempt).unwrap();
    assert_eq!(job.improvements.unwrap().repositories, vec!["role".into()]);
    let findings = o.db.improvement_findings(&attempt.id).unwrap().unwrap();
    assert_eq!(
        findings.state,
        artidezi_store::model::FindingsState::Pending
    );
    let document = findings.document.unwrap();
    assert_eq!(
        document.sha256,
        hex::encode(sha2::Sha256::digest(format!("{FINDINGS}\n")))
    );
    assert!(o.artifacts.contains(&document));
    // The record never lists it.
    let record: artidezi_contract::AttemptRecord = o
        .artifacts
        .get_json(attempt.attempt_record.as_ref().unwrap())
        .unwrap();
    assert!(record.artifacts.iter().all(|a| a.sha256 != document.sha256));
}

#[tokio::test(flavor = "multi_thread")]
async fn improvement_offers_are_authorized_limited_and_need_an_offering_job() {
    let w = world_with_setup(None, |o| {
        enable_improvements(o);
        o.create_manual_task("roles", "Inspect", "test", &Default::default())
            .unwrap();
        o.db.lease_next_attempt(
            "personal",
            "w1",
            SignedDuration::from_hours(1),
            Timestamp::now(),
        )
        .unwrap()
        .unwrap();
    })
    .await;
    let attempt = {
        let o = w.state.orchestrator.lock().unwrap();
        let task = o.db.list_tasks(None).unwrap().remove(0);
        o.db.latest_attempt(&task.id).unwrap().unwrap()
    };
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    let post = |bytes: &[u8], token: &str| {
        agent
            .post(format!(
                "{}/worker/v1/attempts/{}/improvements",
                w.base_url, attempt.id
            ))
            .header("Authorization", &format!("Bearer {token}"))
            .send(bytes)
            .unwrap()
            .status()
            .as_u16()
    };
    assert_eq!(post(b"{}", "wrong"), 403);
    assert_eq!(post(b"{}", "worker-2-secret"), 403);
    // An oversized document is refused on its announced length, before the server reads it. A
    // client still writing the body may see the connection close first, so the request announces
    // the length and sends no body: the refusal is read before anything else is written.
    let oversized = {
        use std::io::{BufRead, Write};
        let address = w.base_url.trim_start_matches("http://");
        let mut stream = std::net::TcpStream::connect(address).unwrap();
        write!(
            stream,
            "POST /worker/v1/attempts/{}/improvements HTTP/1.1\r\nHost: {address}\r\n\
             Authorization: Bearer worker-secret\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n",
            attempt.id,
            artidezi_contract::improvements::IMPROVEMENTS_MAX_BYTES + 1
        )
        .unwrap();
        let mut status = String::new();
        std::io::BufReader::new(stream)
            .read_line(&mut status)
            .unwrap();
        status
    };
    assert!(oversized.starts_with("HTTP/1.1 413 "), "{oversized}");
    // A body at the limit is read in full, and refused for another reason.
    let limit = vec![b' '; artidezi_contract::improvements::IMPROVEMENTS_MAX_BYTES as usize];
    assert_eq!(post(&limit, "worker-secret"), 409);
    // A manual task's job offers no improvements.
    assert_eq!(post(FINDINGS.as_bytes(), "worker-secret"), 409);
    let o = w.state.orchestrator.lock().unwrap();
    assert!(o.db.improvement_findings(&attempt.id).unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_improvement_offers_store_only_the_kept_document() {
    use sha2::Digest;
    let w = world_with_setup(None, enable_improvements).await;
    open_update(&w);
    let attempt = {
        let mut o = w.state.orchestrator.lock().unwrap();
        list_improvement_issues(&o);
        o.scan_pull_requests(Some("roles"), true).unwrap();
        o.db.lease_next_attempt(
            "personal",
            "w1",
            SignedDuration::from_hours(1),
            Timestamp::now(),
        )
        .unwrap()
        .unwrap()
        .0
    };
    // Large bodies widen the window between the existing-document check and the stored row.
    let bodies: Vec<Vec<u8>> = (0..64)
        .map(|n| format!("{FINDINGS}{}{n}", " ".repeat(200 * 1024)).into_bytes())
        .collect();
    let url = format!(
        "{}/worker/v1/attempts/{}/improvements",
        w.base_url, attempt.id
    );
    let post = |bytes: &[u8]| {
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .new_agent()
            .post(&url)
            .header("Authorization", "Bearer worker-secret")
            .send(bytes)
            .unwrap()
            .status()
            .as_u16()
    };
    let start = std::sync::Barrier::new(bodies.len());
    let statuses: Vec<u16> = std::thread::scope(|scope| {
        let handles: Vec<_> = bodies
            .iter()
            .map(|body| {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    post(body)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let accepted: Vec<usize> = (0..bodies.len()).filter(|&i| statuses[i] == 204).collect();
    assert_eq!(accepted.len(), 1, "{statuses:?}");
    assert!(
        statuses.iter().all(|&s| s == 204 || s == 409),
        "{statuses:?}"
    );
    let winner = accepted[0];
    let o = w.state.orchestrator.lock().unwrap();
    let stored: Vec<usize> = (0..bodies.len())
        .filter(|&i| {
            o.artifacts
                .contains(&artidezi_contract::common::ArtifactRef {
                    sha256: hex::encode(sha2::Sha256::digest(&bodies[i])),
                    size: bodies[i].len() as u64,
                })
        })
        .collect();
    assert_eq!(stored, vec![winner]);
    let document =
        o.db.improvement_findings(&attempt.id)
            .unwrap()
            .unwrap()
            .document
            .unwrap();
    assert_eq!(
        document.sha256,
        hex::encode(sha2::Sha256::digest(&bodies[winner]))
    );
    drop(o);
    // Retrying the kept document still succeeds; another one is still refused.
    assert_eq!(post(&bodies[winner]), 204);
    assert_eq!(post(&bodies[(winner + 1) % bodies.len()]), 409);
}

#[tokio::test(flavor = "multi_thread")]
async fn held_manual_proposals_offer_retry_publication() {
    let w = world_with_ui(Some(UiConfig::new(false))).await;
    let (status, task) = admin(
        &w.base_url,
        "POST",
        "/admin/v1/tasks",
        Some(
            serde_json::json!({"project": "roles", "instructions": "Record a change.", "created_by": "test-admin"}),
        ),
        "admin-secret",
    );
    assert_eq!(status, 200);
    let task_id = task["id"].as_str().unwrap().to_owned();
    let number = task["number"].as_u64().unwrap();
    // Publication fails once after the worker's result is accepted.
    w.forge.fail_next_create("org/role");
    let worker = daemon(&w, "worker-secret");
    assert!(
        tokio::task::spawn_blocking(move || worker.run_once())
            .await
            .unwrap()
            .unwrap()
    );
    let held = w
        .state
        .orchestrator
        .lock()
        .unwrap()
        .db
        .get_task(&task_id)
        .unwrap();
    assert_eq!(held.state, artidezi_store::model::TaskState::NeedsHuman);

    let cookie = login_browser(&w.base_url);
    let path = format!("/tasks/{number}");
    let (_, _, page) = browser_request(&w.base_url, &path, Some(&cookie), None, None);
    let action = format!("action=\"/tasks/{number}/retry-publication\"");
    assert!(page.contains(&action));
    assert!(page.contains("Request revision"));
    let (status, headers, _) = browser_request(
        &w.base_url,
        &format!("{path}/retry-publication"),
        Some(&cookie),
        Some(&w.base_url),
        Some(&[("csrf", &page_csrf(&page))]),
    );
    assert_eq!(status, 303);
    assert_eq!(headers["location"], path.as_str());
    let o = w.state.orchestrator.lock().unwrap();
    assert_eq!(
        o.db.get_task(&task_id).unwrap().state,
        artidezi_store::model::TaskState::AwaitingReview
    );
    assert_eq!(o.db.list_merge_requests(&task_id).unwrap().len(), 1);
    drop(o);
    let (_, _, page) = browser_request(&w.base_url, &path, Some(&cookie), None, None);
    assert!(!page.contains(&action));
}
