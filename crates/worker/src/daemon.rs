// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! The standalone worker loop: lease, fetch inputs, run the attempt, upload, report, clean up.

use artidezi_contract::time::Timestamp;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use artidezi_contract::common::{ArtifactRef, RepositoryId};
use artidezi_contract::job::Harness;
use artidezi_contract::wire::*;
use artidezi_harness::HarnessAdapter;
use artidezi_harness::claude::ClaudeHarness;
use artidezi_harness::codex::CodexHarness;
use artidezi_harness::fake::FakeHarness;
use artidezi_harness::pi::PiHarness;

use crate::client::Client;
use crate::{
    AttemptInputs, AttemptOutput, Cancellation, PreviousInputs, Result, WorkerConfig, WorkerError,
    io_err, run_attempt_cancellable,
};

const RETRY_PAUSE: Duration = Duration::from_secs(1);
const HEARTBEAT_RETRY_PAUSE: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub struct DaemonConfig {
    pub orchestrator_url: String,
    /// Permits sending the token over plain HTTP to a non-loopback host.
    pub allow_insecure_orchestrator_url: bool,
    pub token: String,
    pub worker: WorkerConfig,
    pub poll_interval: Duration,
    /// Tags advertised to the orchestrator, which projects can require.
    pub tags: Vec<String>,
    /// Path of the Codex binary, when this worker offers the `codex` harness.
    pub codex_binary: Option<PathBuf>,
    pub pi_binary: Option<PathBuf>,
    /// Path of the Claude Code binary, when this worker offers the `claude` harness.
    pub claude_binary: Option<PathBuf>,
    /// Path of a scripted fake harness, for test deployments only.
    pub fake_script: Option<PathBuf>,
}

pub struct Daemon {
    config: DaemonConfig,
    client: Client,
    harnesses: BTreeMap<Harness, Box<dyn HarnessAdapter>>,
    quarantined: AtomicBool,
    /// Whether the last check found too little free space, so that it is logged once per episode.
    low_on_disk: AtomicBool,
    shutdown: Cancellation,
}

struct Heartbeat {
    cancellation: Cancellation,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Older controllers reject the optional cache and cost usage fields, so drop them unless the lease
/// says they are accepted. The uploaded record is read from `out/attempt.json`, so rewrite it too.
fn negotiate_usage(output: &mut AttemptOutput, accepts_usage_details: bool) -> Result<()> {
    if accepts_usage_details {
        return Ok(());
    }
    let Some(usage) = &mut output.record.harness.usage else {
        return Ok(());
    };
    if usage.cache_read_input_tokens.is_none()
        && usage.cache_creation_input_tokens.is_none()
        && usage.cost_usd.is_none()
    {
        return Ok(());
    }
    usage.cache_read_input_tokens = None;
    usage.cache_creation_input_tokens = None;
    usage.cost_usd = None;
    let path = output.workspace.join("out/attempt.json");
    let bytes = serde_json::to_vec_pretty(&output.record)
        .map_err(|e| WorkerError::Invalid(e.to_string()))?;
    std::fs::write(&path, bytes).map_err(io_err(&path))
}

fn is_secure_url(url: &str) -> bool {
    if url.starts_with("https://") {
        return true;
    }
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(rest),
        None => authority.split(':').next().unwrap_or(authority),
    };
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

impl Daemon {
    pub fn new(config: DaemonConfig) -> Result<Self> {
        if !config.allow_insecure_orchestrator_url && !is_secure_url(&config.orchestrator_url) {
            return Err(WorkerError::Invalid(
                "orchestrator_url must use https unless it is a loopback address".into(),
            ));
        }
        let client = Client::new(&config.orchestrator_url, &config.token);
        let mut harnesses: BTreeMap<Harness, Box<dyn HarnessAdapter>> = BTreeMap::new();
        if let Some(binary) = &config.codex_binary {
            harnesses.insert(
                Harness::Codex,
                Box::new(CodexHarness {
                    binary: binary.clone(),
                }),
            );
        }
        if let Some(binary) = &config.pi_binary {
            harnesses.insert(
                Harness::Pi,
                Box::new(PiHarness {
                    binary: binary.clone(),
                }),
            );
        }
        if let Some(binary) = &config.claude_binary {
            harnesses.insert(
                Harness::Claude,
                Box::new(ClaudeHarness {
                    binary: binary.clone(),
                }),
            );
        }
        if let Some(script) = &config.fake_script {
            harnesses.insert(
                Harness::Fake,
                Box::new(FakeHarness {
                    script: script.clone(),
                }),
            );
        }
        if harnesses.is_empty() {
            return Err(WorkerError::Invalid("no harness configured".into()));
        }
        Ok(Self {
            config,
            client,
            harnesses,
            quarantined: AtomicBool::new(false),
            low_on_disk: AtomicBool::new(false),
            shutdown: Cancellation::default(),
        })
    }

    fn quarantine_path(&self) -> PathBuf {
        self.config
            .worker
            .workspaces_root
            .join("worker-quarantine.json")
    }

    fn ensure_healthy(&self) -> Result<()> {
        let path = self.quarantine_path();
        if self.quarantined.load(Ordering::Relaxed) || path.try_exists().map_err(io_err(&path))? {
            self.report_status(true);
            return Err(WorkerError::Quarantined { path });
        }
        Ok(())
    }

    fn quarantine(&self, attempt_id: &str, error: &WorkerError) {
        // Latch before filesystem I/O; failure to persist must not permit another lease.
        self.quarantined.store(true, Ordering::Relaxed);
        let path = self.quarantine_path();
        let record = serde_json::json!({
            "at": Timestamp::now(),
            "attempt_id": attempt_id,
            "worker_id": self.config.worker.worker_id,
            "reason": error.to_string(),
        });
        let persist = || -> Result<()> {
            std::fs::create_dir_all(&self.config.worker.workspaces_root).map_err(io_err(&path))?;
            std::fs::write(
                &path,
                serde_json::to_vec_pretty(&record).expect("JSON value"),
            )
            .map_err(io_err(&path))
        };
        if let Err(error) = persist() {
            tracing::error!(%error, "could not persist worker quarantine marker");
        }
        self.report_status(true);
        tracing::error!(attempt = attempt_id, %error, marker = %path.display(),
            "worker quarantined; heartbeats stopped; recover environment before removing marker and restarting worker");
    }

    /// Whether every filesystem attempts write to has `min_free_disk_bytes` available to the
    /// worker's user. An attempt that starts short of space fails midway, leaving a failed task
    /// behind; waiting keeps it queued, and the log and the controller's Workers page say why.
    /// A filesystem that cannot be measured counts as short. Logged when this changes.
    fn enough_free_disk(&self) -> bool {
        let Some(minimum) = self.config.worker.min_free_disk_bytes else {
            return true;
        };
        let worker = &self.config.worker;
        // Attempts create it anyway; a fresh worker would otherwise not be measured.
        let _ = std::fs::create_dir_all(&worker.workspaces_root);
        let short: Vec<String> = std::iter::once((&worker.workspaces_root, false))
            .chain(worker.system_tmp_dirs.iter().map(|dir| (dir, true)))
            .filter_map(
                |(path, skip_tmpfs)| match free_disk_bytes(path, skip_tmpfs) {
                    Ok(Some(free)) if free < minimum => Some(format!(
                        "{} has {} MiB free",
                        path.display(),
                        free / (1024 * 1024)
                    )),
                    Ok(_) => None,
                    Err(error) => Some(format!("{} cannot be measured ({error})", path.display())),
                },
            )
            .collect();
        let was_short = self.low_on_disk.swap(!short.is_empty(), Ordering::Relaxed);
        if !short.is_empty() && !was_short {
            tracing::warn!(
                minimum_mib = minimum / (1024 * 1024),
                "taking no work until there is enough free disk space: {}",
                short.join(", ")
            );
        } else if short.is_empty() && was_short {
            tracing::info!("enough free disk space again; taking work");
        }
        short.is_empty()
    }

    fn advertised(&self) -> Result<Vec<AdvertisedHarness>> {
        let mut list = vec![];
        for (harness, adapter) in &self.harnesses {
            list.push(AdvertisedHarness {
                name: format!("{harness:?}").to_lowercase(),
                version: adapter.installed_version().map_err(WorkerError::Harness)?,
            });
        }
        Ok(list)
    }

    fn report_status(&self, quarantined: bool) {
        if let Err(error) = self.client.status(&WorkerStatusRequest {
            worker_pool: self.config.worker.worker_pool.clone(),
            worker_id: self.config.worker.worker_id.clone(),
            quarantined,
            waiting_for_disk: self.low_on_disk.load(Ordering::Relaxed),
        }) {
            tracing::warn!(%error, "worker presence report failed");
        }
    }

    /// Leases and processes at most one attempt. Returns whether there was work.
    pub fn run_once(&self) -> Result<bool> {
        self.ensure_healthy()?;
        if let Some(max_age) = self.config.worker.retained_workspace_max_age {
            prune_retained_workspaces(&self.config.worker.workspaces_root, max_age);
        }
        let enough_disk = self.enough_free_disk();
        self.report_status(false);
        // Before probing the harnesses, which write temporary files themselves.
        if !enough_disk {
            return Ok(false);
        }
        let advertised = self.advertised().inspect_err(|error| {
            if matches!(
                error,
                WorkerError::Harness(artidezi_harness::HarnessError::UnstoppableProcess { .. })
            ) {
                self.quarantine("preflight", error);
            }
        })?;
        let request = LeaseRequest {
            worker_pool: self.config.worker.worker_pool.clone(),
            worker_id: self.config.worker.worker_id.clone(),
            supported_job_schema_versions: artidezi_contract::job::SUPPORTED_JOB_SCHEMA_VERSIONS
                .to_vec(),
            harnesses: advertised,
            tags: self.config.tags.clone(),
        };
        let Some(lease) = self.client.lease(&request)? else {
            return Ok(false);
        };
        let attempt_id = lease.attempt_id.to_string();
        if !artidezi_contract::validate::is_plain_id(&attempt_id) {
            return Err(WorkerError::Invalid(format!(
                "attempt id {attempt_id:?} is not a plain name"
            )));
        }
        tracing::info!(attempt = %attempt_id, number = lease.attempt_number, "leased attempt");

        let inputs_dir = self
            .config
            .worker
            .workspaces_root
            .join("inputs")
            .join(&attempt_id);
        let heartbeat = self.heartbeat(&lease);
        let mut tmp_baselines: Vec<_> = self
            .config
            .worker
            .system_tmp_dirs
            .iter()
            .filter_map(|dir| TmpBaseline::take(dir))
            .collect();
        let result = self.process(&lease, &inputs_dir, &heartbeat.cancellation);
        drop(heartbeat);
        if let Err(
            error @ (WorkerError::UnstoppableProcess { .. }
            | WorkerError::Harness(artidezi_harness::HarnessError::UnstoppableProcess {
                ..
            })),
        ) = &result
        {
            self.quarantine(&attempt_id, error);
        } else {
            let _ = std::fs::remove_dir_all(&inputs_dir);
            scrub_retained_workspace(&self.config.worker.workspaces_root.join(&attempt_id));
            for baseline in &mut tmp_baselines {
                baseline.sweep();
            }
        }
        match result {
            Err(WorkerError::Cancelled) => {
                tracing::info!(attempt = %attempt_id, "attempt revoked; stopped work and retained workspace");
                Ok(true)
            }
            Ok(state) => {
                tracing::info!(attempt = %attempt_id, state, "attempt reported");
                Ok(true)
            }
            Err(e) => {
                tracing::error!(attempt = %attempt_id, "attempt processing failed: {e}");
                Err(e)
            }
        }
    }

    fn heartbeat(&self, lease: &LeaseResponse) -> Heartbeat {
        let cancellation = Cancellation::default();
        let stop = Arc::new(AtomicBool::new(false));
        let heartbeat = {
            let stop = stop.clone();
            let cancellation = cancellation.clone();
            let shutdown = self.shutdown.clone();
            let client = Client::new(&self.config.orchestrator_url, &self.config.token);
            let attempt_id = lease.attempt_id.to_string();
            let worker_id = self.config.worker.worker_id.clone();
            let lease_ttl_seconds = lease.lease_ttl_seconds;
            let every = Duration::from_secs((lease_ttl_seconds / 3).clamp(1, 30));
            // Renew as soon as the orchestrator returns: the lease may be about to expire.
            let retry = every.min(HEARTBEAT_RETRY_PAUSE);
            std::thread::spawn(move || {
                let mut last_confirmed = Instant::now();
                let ttl = Duration::from_secs(lease_ttl_seconds);
                let step = Duration::from_millis(250);
                let mut wait = every;
                'outer: loop {
                    // Sleep in small steps so the join after the attempt returns promptly.
                    let mut slept = Duration::ZERO;
                    while slept < wait {
                        if stop.load(Ordering::Relaxed) {
                            break 'outer;
                        }
                        if shutdown.is_cancelled() {
                            cancellation.cancel();
                            break 'outer;
                        }
                        std::thread::sleep(step);
                        slept += step;
                    }
                    match client.heartbeat(&attempt_id, &worker_id) {
                        Err(WorkerError::Cancelled) => {
                            cancellation.cancel();
                            break;
                        }
                        Err(e) => {
                            tracing::warn!(attempt = %attempt_id, "heartbeat failed: {e}");
                            if last_confirmed.elapsed() >= ttl {
                                cancellation.cancel();
                                break;
                            }
                            wait = retry;
                        }
                        Ok(()) => {
                            last_confirmed = Instant::now();
                            wait = every;
                        }
                    }
                }
            })
        };

        Heartbeat {
            cancellation,
            stop,
            thread: Some(heartbeat),
        }
    }

    fn process(
        &self,
        lease: &LeaseResponse,
        inputs_dir: &std::path::Path,
        cancellation: &Cancellation,
    ) -> Result<String> {
        let attempt_id = lease.attempt_id.to_string();
        let job = &lease.job;
        let problems = artidezi_contract::validate::validate_job(job);
        if !problems.is_empty() {
            return Err(WorkerError::Invalid(format!(
                "orchestrator sent an invalid job: {problems:?}"
            )));
        }
        let adapter = self
            .harnesses
            .get(&job.agent_profile.harness)
            .ok_or_else(|| {
                WorkerError::Invalid(format!(
                    "harness {:?} is not configured",
                    job.agent_profile.harness
                ))
            })?;

        let lease_ttl = Duration::from_secs(lease.lease_ttl_seconds);
        let download = |artifact: &ArtifactRef, path: &std::path::Path| {
            self.retrying(lease_ttl, cancellation, || {
                self.client.download(&attempt_id, artifact, path)
            })
        };

        // Fetch every bundle the job references.
        std::fs::create_dir_all(inputs_dir).map_err(io_err(inputs_dir))?;
        let mut snapshot_bundles = BTreeMap::new();
        let mut input_ref_bundles = BTreeMap::new();
        for repo in &job.repositories {
            let path = inputs_dir.join(format!("{}.snapshot.bundle", repo.id));
            download(&repo.snapshot_bundle, &path)?;
            snapshot_bundles.insert(repo.id.clone(), path);
            for input in &repo.input_refs {
                let path = inputs_dir.join(format!("{}.{}.bundle", repo.id, input.name));
                download(&input.bundle, &path)?;
                input_ref_bundles.insert((repo.id.clone(), input.name.clone()), path);
            }
        }
        let previous = match &job.previous_attempt {
            Some(prev) => {
                let doc_path = inputs_dir.join("previous-attempt.json");
                download(&prev.attempt_document, &doc_path)?;
                let result_document = match &prev.result_document {
                    Some(r) => {
                        let p = inputs_dir.join("previous-result.json");
                        download(r, &p)?;
                        Some(std::fs::read(&p).map_err(io_err(&p))?)
                    }
                    None => None,
                };
                let mut commit_bundles: BTreeMap<RepositoryId, PathBuf> = BTreeMap::new();
                for (repo_id, bundle) in &prev.commit_bundles {
                    let p = inputs_dir.join(format!("previous-{repo_id}.bundle"));
                    download(bundle, &p)?;
                    commit_bundles.insert(repo_id.clone(), p);
                }
                Some(PreviousInputs {
                    attempt_document: std::fs::read(&doc_path).map_err(io_err(&doc_path))?,
                    result_document,
                    commit_bundles,
                })
            }
            None => None,
        };
        let job_bytes =
            serde_json::to_vec_pretty(job).map_err(|e| WorkerError::Invalid(e.to_string()))?;
        // The record must reference the job by the orchestrator's stored hash, which may differ
        // from our re-serialization; run_attempt hashes what it is given.
        let job_bytes = match self.fetch_job_bytes(&attempt_id, lease, cancellation) {
            Ok(bytes) => bytes,
            Err(_) => job_bytes,
        };

        cancellation.check()?;
        // Recheck after downloads before starting any repository commands. A transient failure
        // is advisory; the controller remains authoritative when uploads are attempted.
        self.check_lease(&attempt_id)?;

        let outcome = run_attempt_cancellable(
            &self.config.worker,
            adapter.as_ref(),
            &AttemptInputs {
                job,
                job_bytes: &job_bytes,
                task_document: lease.task_document.as_bytes(),
                snapshot_bundles,
                input_ref_bundles,
                previous,
            },
            cancellation,
        );
        let mut output = outcome?;
        negotiate_usage(&mut output, lease.accepts_usage_details)?;
        cancellation.check()?;
        self.check_lease(&attempt_id)?;

        // Best effort and before the ordinary uploads, so the verdict waits at most its timeout.
        if let Some(path) = &output.improvements {
            self.offer_improvements(&attempt_id, path);
        }
        cancellation.check()?;

        // Upload, then report; the workspace is destroyed only after the orchestrator accepted.
        let mut artifacts = BTreeMap::new();
        for staged in &output.artifacts {
            cancellation.check()?;
            let stored = self.retrying(lease_ttl, cancellation, || {
                self.client
                    .upload(&attempt_id, &staged.artifact, &staged.path)
            })?;
            artifacts.insert(staged.name.clone(), stored);
        }
        let record_path = output.workspace.join("out/attempt.json");
        let record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record_path).map_err(io_err(&record_path))?)
                .map_err(|e| WorkerError::Invalid(e.to_string()))?;
        let request = RecordRequest {
            worker_id: self.config.worker.worker_id.clone(),
            record,
            artifacts,
        };
        let response = self.retrying(lease_ttl, cancellation, || {
            self.client.record(&attempt_id, &request)
        })?;
        output.cleanup()?;
        Ok(response.attempt_state)
    }

    /// Offers `improvements.json` once. Whatever happens is only logged: findings never block
    /// the attempt's uploads or record.
    fn offer_improvements(&self, attempt_id: &str, path: &std::path::Path) {
        let bytes = match read_improvements(path) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                tracing::info!(attempt_id, "the agent wrote no improvements.json");
                return;
            }
            Err(problem) => {
                tracing::warn!(attempt_id, "improvements.json not offered: {problem}");
                return;
            }
        };
        match self.client.offer_improvements(attempt_id, &bytes) {
            Ok(()) => tracing::info!(attempt_id, size = bytes.len(), "offered improvements.json"),
            Err(error) => {
                tracing::warn!(attempt_id, %error, "the controller did not take improvements.json")
            }
        }
    }

    /// Waits out an orchestrator restart instead of giving up on the attempt.
    /// The lease is what the orchestrator would wait for, so waiting longer gains nothing.
    fn retrying<T>(
        &self,
        patience: Duration,
        cancellation: &Cancellation,
        mut send: impl FnMut() -> Result<T>,
    ) -> Result<T> {
        let deadline = Instant::now() + patience;
        loop {
            cancellation.check()?;
            match send() {
                Err(error) if error.is_transient() && Instant::now() < deadline => {
                    tracing::warn!("retrying: {error}");
                    self.pause(RETRY_PAUSE);
                }
                result => return result,
            }
        }
    }

    fn check_lease(&self, attempt_id: &str) -> Result<()> {
        match self
            .client
            .heartbeat(attempt_id, &self.config.worker.worker_id)
        {
            Err(WorkerError::Cancelled) => Err(WorkerError::Cancelled),
            Err(error) => {
                tracing::warn!(attempt = %attempt_id, "heartbeat failed: {error}");
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }

    /// The stored `job.json` bytes, so `attempt.json` can reference the same hash.
    fn fetch_job_bytes(
        &self,
        attempt_id: &str,
        lease: &LeaseResponse,
        cancellation: &Cancellation,
    ) -> Result<Vec<u8>> {
        let path = self
            .config
            .worker
            .workspaces_root
            .join("inputs")
            .join(attempt_id)
            .join("job.json");
        let lease_ttl = Duration::from_secs(lease.lease_ttl_seconds);
        self.retrying(lease_ttl, cancellation, || {
            self.client.download(attempt_id, &lease.job_artifact, &path)
        })?;
        std::fs::read(&path).map_err(io_err(&path))
    }

    /// Polls until SIGTERM, which also stops any running attempt. Errors are logged and retried.
    pub fn run(&self) -> Result<()> {
        self.shutdown
            .on_terminate()
            .map_err(|e| WorkerError::Invalid(format!("handling SIGTERM: {e}")))?;
        while !self.shutdown.is_cancelled() {
            match self.run_once() {
                Ok(true) => continue,
                Ok(false) => self.pause(self.config.poll_interval),
                Err(WorkerError::Quarantined { path }) => {
                    tracing::error!(marker = %path.display(), "worker quarantined; recovery and supervisor restart required");
                    while !self.shutdown.is_cancelled() {
                        self.report_status(true);
                        self.pause(Duration::from_secs(30));
                    }
                }
                Err(e) => {
                    tracing::error!("worker iteration failed: {e}");
                    self.pause(self.config.poll_interval);
                }
            }
        }
        tracing::info!("worker stopped");
        Ok(())
    }

    fn pause(&self, duration: Duration) {
        let deadline = Instant::now() + duration;
        while !self.shutdown.is_cancelled() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(100)));
        }
    }
}

/// A workspace left behind after processing helps debugging, but must not keep credential copies
/// in `home` or arbitrary tool scratch, possibly large, in `tmp`. Checkouts and logs stay.
/// Best effort: a failure, such as a directory a tool made unwritable, is logged for the operator.
/// Its modification time is then set to now, which starts `retained_workspace_max_age`.
fn scrub_retained_workspace(workspace: &std::path::Path) {
    for dir in ["home", "tmp"] {
        let path = workspace.join(dir);
        match std::fs::remove_dir_all(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!(path = %path.display(), "could not scrub retained workspace: {error}");
            }
            _ => {}
        }
    }
    let stamp = open_dir_nofollow(workspace).and_then(|dir| dir.set_modified(SystemTime::now()));
    match stamp {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            tracing::warn!(path = %workspace.display(), "could not mark retained workspace: {error}");
        }
        _ => {}
    }
}

/// Bytes available to unprivileged users on the filesystem holding `path`. With `skip_tmpfs`,
/// `None` for a tmpfs: a temporary directory there is memory, sized on its own (such as a
/// container's `/tmp`), not the disk this guards.
fn free_disk_bytes(path: &std::path::Path, skip_tmpfs: bool) -> std::io::Result<Option<u64>> {
    if skip_tmpfs
        && nix::sys::statfs::statfs(path)?.filesystem_type() == nix::sys::statfs::TMPFS_MAGIC
    {
        return Ok(None);
    }
    let stat = nix::sys::statvfs::statvfs(path)?;
    Ok(Some(
        stat.blocks_available().saturating_mul(stat.fragment_size()),
    ))
}

/// Opens a directory without following a symlink at `path` or blocking on a FIFO there.
fn open_dir_nofollow(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
}

/// Tools that hard-code `/tmp` instead of honoring `TMPDIR` leave files there, and on hosts where
/// `/tmp` is a tmpfs they hold memory until removed. The top-level entries of such a directory,
/// recorded before an attempt, so that what the attempt adds can be removed after it.
///
/// Entries are told apart by device and inode, not by name or birth time: an entry renamed within
/// the directory is still the old one (moved into a new directory, it goes with it), and birth times
/// are not available everywhere (Rust's standard library reads them only on glibc). A reused inode
/// can only keep a new entry, never remove an old one. It cannot tell this daemon's files from those
/// of another process of the same user, so it is only enabled for directories of the worker's own.
struct TmpBaseline {
    dir: PathBuf,
    /// The directory as opened before the attempt, so that the sweep acts on the same one.
    handle: nix::dir::Dir,
    entries: std::collections::HashSet<(u64, u64)>,
}

impl TmpBaseline {
    /// `None`, logged, if the directory cannot be listed: then nothing is known to be the attempt's.
    fn take(dir: &std::path::Path) -> Option<Self> {
        let record = || -> std::io::Result<_> {
            let mut handle = fsat::open_dir(dir)?;
            let mut entries = std::collections::HashSet::new();
            for name in fsat::names(&mut handle)? {
                match fsat::stat_at(&handle, &name) {
                    Ok(stat) => {
                        entries.insert((stat.st_dev, stat.st_ino));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            Ok((handle, entries))
        };
        match record() {
            Ok((handle, entries)) => Some(Self {
                dir: dir.to_owned(),
                handle,
                entries,
            }),
            Err(error) => {
                tracing::warn!(path = %dir.display(), "could not record temporary files; they will not be swept: {error}");
                None
            }
        }
    }

    /// Removes the top-level entries that this process's user owns and that were not there before.
    /// Best effort: failures are logged for the operator.
    fn sweep(&mut self) {
        let uid = nix::unistd::geteuid().as_raw();
        let handle = &mut self.handle;
        let names = match fsat::names(handle) {
            Ok(names) => names,
            Err(error) => {
                tracing::warn!(path = %self.dir.display(), "could not sweep temporary files: {error}");
                return;
            }
        };
        let mut removed = 0usize;
        for name in names {
            let path = self.dir.join(&name);
            let stat = match fsat::stat_at(handle, &name) {
                Ok(stat) => stat,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    tracing::warn!(path = %path.display(), "could not inspect temporary files: {error}");
                    continue;
                }
            };
            if stat.st_uid != uid || self.entries.contains(&(stat.st_dev, stat.st_ino)) {
                continue;
            }
            match fsat::remove(handle, &name, &stat) {
                Ok(()) => removed += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(path = %path.display(), "could not remove temporary files: {error}");
                }
            }
        }
        if removed > 0 {
            tracing::info!(path = %self.dir.display(), removed, "removed temporary files the attempt left behind");
        }
    }
}

/// Removes attempt workspaces and inputs that a previous attempt left behind (it was revoked, or
/// failed before the controller accepted its record) once they are `max_age` old, judged by their
/// modification time, which the attempt's cleanup set when it scrubbed them. Runs between attempts
/// only, so none of them belongs to a running attempt. The configured root may be a symlink;
/// nothing below it is followed. Best effort: failures are logged for the operator, for example on
/// files that a task's container wrote as root.
fn prune_retained_workspaces(workspaces_root: &std::path::Path, max_age: Duration) {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |now| now.as_secs());
    let root = match fsat::open_dir(workspaces_root) {
        Ok(root) => root,
        Err(error) => {
            tracing::warn!(path = %workspaces_root.display(), "could not list retained workspaces: {error}");
            return;
        }
    };
    let inputs = fsat::open_child_dir(&root, std::ffi::OsStr::new("inputs")).and_then(|inputs| {
        if fsat::same_device(&inputs, &root)? {
            Ok(inputs)
        } else {
            Err(std::io::Error::other("a mount point"))
        }
    });
    let inputs = match inputs {
        Ok(inputs) => Some(inputs),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            tracing::warn!(path = %workspaces_root.join("inputs").display(), "retained inputs are not removed: {error}");
            None
        }
    };
    let dirs = [
        (workspaces_root.to_owned(), Some(root)),
        (workspaces_root.join("inputs"), inputs),
    ];
    for (dir, handle) in dirs {
        let Some(mut handle) = handle else { continue };
        let names = match fsat::names(&mut handle) {
            Ok(names) => names,
            Err(error) => {
                tracing::warn!(path = %dir.display(), "could not list retained workspaces: {error}");
                continue;
            }
        };
        for name in names {
            if !name.to_string_lossy().starts_with("att_") {
                continue;
            }
            let path = dir.join(&name);
            let Ok(stat) = fsat::stat_at(&handle, &name) else {
                continue;
            };
            let modified = u64::try_from(stat.st_mtime).unwrap_or(0);
            if now.saturating_sub(modified) < max_age.as_secs() {
                continue;
            }
            match fsat::remove(&handle, &name, &stat) {
                Ok(()) => tracing::info!(path = %path.display(), "removed retained workspace"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(path = %path.display(), "could not remove retained workspace: {error}");
                }
            }
        }
    }
}

/// Removal relative to open directories, so that nothing a leftover process swaps in while it runs,
/// such as a symlink in place of a checked directory, redirects it, and depth is not limited by
/// path length.
mod fsat {
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::os::unix::ffi::OsStrExt;

    use nix::dir::Dir;
    use nix::fcntl::{AtFlags, OFlag};
    use nix::sys::stat::{FileStat, Mode, SFlag, fstat, fstatat};
    use nix::unistd::{UnlinkatFlags, unlinkat};

    const DIR: OFlag = OFlag::O_RDONLY
        .union(OFlag::O_DIRECTORY)
        .union(OFlag::O_CLOEXEC)
        .union(OFlag::O_NONBLOCK);

    /// Opens a configured directory, following a symlink there.
    pub(super) fn open_dir(path: &std::path::Path) -> io::Result<Dir> {
        Ok(Dir::open(path, DIR, Mode::empty())?)
    }

    /// Opens a directory in `parent`, refusing a symlink there.
    pub(super) fn open_child_dir(parent: &Dir, name: &OsStr) -> io::Result<Dir> {
        Ok(Dir::openat(
            parent,
            name,
            DIR | OFlag::O_NOFOLLOW,
            Mode::empty(),
        )?)
    }

    pub(super) fn names(dir: &mut Dir) -> io::Result<Vec<OsString>> {
        let mut names = vec![];
        for entry in dir.iter() {
            let name = entry?.file_name().to_bytes().to_owned();
            if name != b"." && name != b".." {
                names.push(OsStr::from_bytes(&name).to_owned());
            }
        }
        Ok(names)
    }

    /// Like `lstat` of the entry.
    pub(super) fn stat_at(dir: &Dir, name: &OsStr) -> io::Result<FileStat> {
        Ok(fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)?)
    }

    pub(super) fn same_device(a: &Dir, b: &Dir) -> io::Result<bool> {
        Ok(fstat(a)?.st_dev == fstat(b)?.st_dev)
    }

    fn is_dir(stat: &FileStat) -> bool {
        SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFDIR
    }

    /// Removes a file, a symlink (not its target) or a directory tree from `parent`, as `stat`
    /// described it. Directories on another filesystem than `parent`'s are mount points: they and
    /// the directories containing them stay, and an error says so. A bind mount of the same
    /// filesystem cannot be told apart this way, but only root can make one visible to the worker.
    pub(super) fn remove(parent: &Dir, name: &OsStr, stat: &FileStat) -> io::Result<()> {
        if !is_dir(stat) {
            return Ok(unlinkat(parent, name, UnlinkatFlags::NoRemoveDir)?);
        }
        if stat.st_dev != fstat(parent)?.st_dev {
            return Err(io::Error::other("contains a mount point; left in place"));
        }
        let mut dir = open_child_dir(parent, name)?;
        let opened = fstat(&dir)?;
        if (opened.st_dev, opened.st_ino) != (stat.st_dev, stat.st_ino) {
            return Err(io::Error::other(
                "replaced while being removed; left in place",
            ));
        }
        let mut kept = None;
        for child in names(&mut dir)? {
            let outcome =
                stat_at(&dir, &child).and_then(|child_stat| remove(&dir, &child, &child_stat));
            match outcome {
                Err(error) if error.kind() != io::ErrorKind::NotFound => kept = Some(error),
                _ => {}
            }
        }
        drop(dir);
        match kept {
            Some(error) => Err(error),
            None => Ok(unlinkat(parent, name, UnlinkatFlags::RemoveDir)?),
        }
    }
}

/// Reads `improvements.json` without following links or blocking on a FIFO, and never more than
/// one byte past the limit, so a process still writing it cannot stall or exhaust the worker.
fn read_improvements(path: &std::path::Path) -> std::result::Result<Option<Vec<u8>>, String> {
    use artidezi_contract::improvements::IMPROVEMENTS_MAX_BYTES;
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
    {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot open it: {error}")),
        Ok(file) => file,
    };
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect it: {error}"))?;
    if !metadata.file_type().is_file() {
        return Err("it is not a regular file".into());
    }
    let mut bytes = Vec::new();
    file.take(IMPROVEMENTS_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read it: {error}"))?;
    if bytes.len() as u64 > IMPROVEMENTS_MAX_BYTES {
        return Err(format!(
            "it is above the {IMPROVEMENTS_MAX_BYTES} byte limit"
        ));
    }
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    #[test]
    fn improvements_are_read_only_from_a_bounded_regular_file() {
        use artidezi_contract::improvements::IMPROVEMENTS_MAX_BYTES;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("improvements.json");
        assert_eq!(super::read_improvements(&path), Ok(None));
        std::fs::write(&path, b"{}").unwrap();
        assert_eq!(super::read_improvements(&path), Ok(Some(b"{}".to_vec())));
        std::fs::write(&path, vec![b' '; IMPROVEMENTS_MAX_BYTES as usize + 1]).unwrap();
        assert!(super::read_improvements(&path).is_err());
        // A link is not followed, even to a valid file.
        std::fs::remove_file(&path).unwrap();
        let target = dir.path().join("target.json");
        std::fs::write(&target, b"{}").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(super::read_improvements(&path).is_err());
        // A FIFO with no writer is refused instead of blocking the attempt.
        std::fs::remove_file(&path).unwrap();
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).unwrap();
        assert!(super::read_improvements(&path).is_err());
    }

    #[test]
    fn usage_details_are_dropped_from_the_uploaded_record_for_older_controllers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("out")).unwrap();
        let record: artidezi_contract::AttemptRecord = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "attempt_id": "att_1",
            "job": {"sha256": "a".repeat(64), "size": 1},
            "status": "completed",
            "supervisor": {"worker_pool": "p", "worker_id": "w", "version": "dev"},
            "harness": {
                "name": "claude", "version": "2.1.325",
                "started_at": "2026-11-18T09:00:00Z", "finished_at": "2026-11-18T09:01:00Z",
                "usage": {"input_tokens": 100, "output_tokens": 5,
                          "cache_read_input_tokens": 80, "cache_creation_input_tokens": 10,
                          "cost_usd": 0.1}
            },
            "repositories": []
        }))
        .unwrap();
        let mut output = super::AttemptOutput {
            record,
            artifacts: vec![],
            workspace: dir.path().to_path_buf(),
            improvements: None,
        };
        super::negotiate_usage(&mut output, true).unwrap();
        assert!(!dir.path().join("out/attempt.json").exists());
        super::negotiate_usage(&mut output, false).unwrap();
        let uploaded: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("out/attempt.json")).unwrap())
                .unwrap();
        assert_eq!(
            uploaded["harness"]["usage"],
            serde_json::json!({"input_tokens": 100, "output_tokens": 5})
        );
    }

    #[test]
    fn plain_http_is_only_accepted_on_loopback() {
        for url in [
            "https://orchestrator.example",
            "http://127.0.0.1:8080",
            "http://localhost:8080/",
            "http://[::1]:8080",
        ] {
            assert!(super::is_secure_url(url), "{url}");
        }
        for url in [
            "http://orchestrator:8080",
            "http://localhost.example",
            "ftp://x",
        ] {
            assert!(!super::is_secure_url(url), "{url}");
        }
    }

    use super::*;

    fn daemon(root: &std::path::Path) -> Daemon {
        Daemon::new(daemon_config(root)).unwrap()
    }

    fn daemon_config(root: &std::path::Path) -> DaemonConfig {
        DaemonConfig {
            orchestrator_url: "http://127.0.0.1:1".into(),
            allow_insecure_orchestrator_url: false,
            token: "test".into(),
            worker: WorkerConfig {
                worker_pool: "test".into(),
                worker_id: "test".into(),
                workspaces_root: root.to_owned(),
                credentials_root: None,
                max_log_bytes: 1024,
                system_tmp_dirs: vec![],
                retained_workspace_max_age: None,
                min_free_disk_bytes: None,
            },
            poll_interval: Duration::from_millis(1),
            tags: vec![],
            codex_binary: None,
            pi_binary: None,
            claude_binary: None,
            fake_script: Some("/bin/true".into()),
        }
    }

    #[test]
    fn retained_workspace_keeps_evidence_but_not_home_or_scratch() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("att_1");
        for sub in ["home/.codex", "tmp/build", "repos/role", "out"] {
            std::fs::create_dir_all(workspace.join(sub)).unwrap();
        }
        scrub_retained_workspace(&workspace);
        assert!(!workspace.join("home").exists());
        assert!(!workspace.join("tmp").exists());
        assert!(workspace.join("repos/role").is_dir());
        assert!(workspace.join("out").is_dir());
        // A workspace that was never created is not an error.
        scrub_retained_workspace(&dir.path().join("missing"));
    }

    #[test]
    fn system_tmp_sweep_removes_only_what_the_attempt_added() {
        let dir = tempfile::tempdir().unwrap();
        let system_tmp = dir.path().join("tmp");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&system_tmp).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), "x").unwrap();
        std::fs::write(system_tmp.join("earlier"), "x").unwrap();
        std::fs::create_dir(system_tmp.join("earlier-dir")).unwrap();
        let mut baseline = super::TmpBaseline::take(&system_tmp).unwrap();
        std::fs::create_dir_all(system_tmp.join("build/target/debug")).unwrap();
        std::fs::write(system_tmp.join("build/target/debug/big"), "x").unwrap();
        std::fs::write(system_tmp.join("check.log"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, system_tmp.join("link")).unwrap();
        std::os::unix::fs::symlink(&outside, system_tmp.join("build/link")).unwrap();
        // An older directory the attempt only wrote into is not the attempt's,
        std::fs::write(system_tmp.join("earlier-dir/new"), "x").unwrap();
        // and neither is an older file it renamed.
        std::fs::rename(system_tmp.join("earlier"), system_tmp.join("renamed")).unwrap();

        baseline.sweep();

        assert!(system_tmp.join("renamed").exists());
        assert!(system_tmp.join("earlier-dir/new").exists());
        assert!(!system_tmp.join("build").exists());
        assert!(!system_tmp.join("check.log").exists());
        assert!(std::fs::symlink_metadata(system_tmp.join("link")).is_err());
        // Symlinks were removed, not followed.
        assert!(outside.join("keep").exists());
        // A directory that cannot be listed is logged, not an error.
        assert!(super::TmpBaseline::take(&dir.path().join("missing")).is_none());
        std::fs::remove_dir_all(&system_tmp).unwrap();
        baseline.sweep();
    }

    #[test]
    fn system_tmp_sweep_removes_trees_deeper_than_a_path_can_name() {
        use nix::fcntl::OFlag;
        use nix::sys::stat::{Mode, mkdirat};

        let dir = tempfile::tempdir().unwrap();
        let mut baseline = super::TmpBaseline::take(dir.path()).unwrap();
        let mut current = nix::dir::Dir::open(
            dir.path(),
            OFlag::O_RDONLY | OFlag::O_DIRECTORY,
            Mode::empty(),
        )
        .unwrap();
        let name = "d".repeat(200);
        for _ in 0..40 {
            mkdirat(&current, name.as_str(), Mode::S_IRWXU).unwrap();
            current = nix::dir::Dir::openat(
                &current,
                name.as_str(),
                OFlag::O_RDONLY | OFlag::O_DIRECTORY,
                Mode::empty(),
            )
            .unwrap();
        }
        drop(current);

        baseline.sweep();

        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn system_tmp_sweep_stays_in_the_directory_it_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second, link) = (
            dir.path().join("first"),
            dir.path().join("second"),
            dir.path().join("tmp"),
        );
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        std::fs::write(second.join("keep"), "x").unwrap();
        std::os::unix::fs::symlink(&first, &link).unwrap();
        let mut baseline = super::TmpBaseline::take(&link).unwrap();
        std::fs::write(first.join("new"), "x").unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&second, &link).unwrap();

        baseline.sweep();

        assert!(!first.join("new").exists());
        assert!(second.join("keep").exists());
    }

    #[test]
    fn too_little_free_disk_space_takes_no_work() {
        let dir = tempfile::tempdir().unwrap();
        // Not there yet, as on a fresh worker: it is created and measured.
        let root = dir.path().join("workspaces");
        let root = &root;
        let mut config = daemon_config(root);
        config.worker.min_free_disk_bytes = Some(u64::MAX);
        // The orchestrator is unreachable: asking it for work would be an error.
        let worker = Daemon::new(config.clone()).unwrap();
        assert!(!worker.run_once().unwrap());
        assert!(!worker.run_once().unwrap());

        config.worker.min_free_disk_bytes = Some(1);
        assert!(Daemon::new(config.clone()).unwrap().run_once().is_err());

        // What cannot be measured counts as short.
        config.worker.system_tmp_dirs = vec![dir.path().join("missing")];
        assert!(!Daemon::new(config).unwrap().run_once().unwrap());
    }

    #[test]
    fn old_retained_workspaces_are_pruned() {
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("att_old");
        let fresh = root.path().join("att_fresh");
        let old_inputs = root.path().join("inputs/att_old");
        for dir in [&old, &fresh, &old_inputs] {
            std::fs::create_dir_all(dir.join("repos")).unwrap();
        }
        std::fs::write(root.path().join("worker-quarantine.json.example"), "x").unwrap();
        let long_ago = SystemTime::now() - Duration::from_secs(3 * 3600);
        for dir in [&old, &old_inputs] {
            std::fs::File::open(dir)
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        }

        super::prune_retained_workspaces(root.path(), Duration::from_secs(3600));

        assert!(!old.exists());
        assert!(!old_inputs.exists());
        assert!(fresh.exists());
        assert!(root.path().join("inputs").exists());
        assert!(root.path().join("worker-quarantine.json.example").exists());

        // A symlink in place of `inputs` is not followed.
        let elsewhere = tempfile::tempdir().unwrap();
        let outside = elsewhere.path().join("att_outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::File::open(&outside)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        std::fs::remove_dir_all(root.path().join("inputs")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), root.path().join("inputs")).unwrap();
        super::prune_retained_workspaces(root.path(), Duration::from_secs(3600));
        assert!(outside.exists());
    }

    #[test]
    fn scrubbing_restarts_the_retention_of_a_workspace() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("att_failed");
        std::fs::create_dir_all(workspace.join("repos")).unwrap();
        let long_ago = SystemTime::now() - Duration::from_secs(3 * 3600);
        std::fs::File::open(&workspace)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();

        super::scrub_retained_workspace(&workspace);
        super::prune_retained_workspaces(root.path(), Duration::from_secs(3600));

        assert!(workspace.exists());

        // A FIFO in place of the workspace neither blocks nor is followed.
        let fifo = root.path().join("att_fifo");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        super::scrub_retained_workspace(&fifo);
    }

    #[test]
    fn a_symlinked_workspaces_root_is_followed_but_nothing_below_it() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let old = real.join("att_old");
        std::fs::create_dir_all(&old).unwrap();
        let long_ago = SystemTime::now() - Duration::from_secs(3 * 3600);
        std::fs::File::open(&old)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        let root = dir.path().join("root");
        std::os::unix::fs::symlink(&real, &root).unwrap();

        super::prune_retained_workspaces(&root, Duration::from_secs(3600));

        assert!(!old.exists());
    }

    #[test]
    fn retrying_waits_out_an_orchestrator_restart() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = daemon(dir.path());
        let mut failures = vec![
            WorkerError::Unreachable("connection refused".into()),
            WorkerError::Http {
                operation: "record".into(),
                status: 502,
                message: "bad gateway".into(),
            },
            WorkerError::Http {
                operation: "record".into(),
                status: 404,
                message: "404 page not found".into(),
            },
        ];
        let result = daemon.retrying(Duration::from_secs(60), &Cancellation::default(), || {
            failures.pop().map_or(Ok("accepted"), Err)
        });
        assert_eq!(result.unwrap(), "accepted");
    }

    #[test]
    fn retrying_stops_at_a_refusal_or_the_deadline_or_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = daemon(dir.path());
        let mut tries = 0;
        let refused = daemon.retrying(Duration::from_secs(60), &Cancellation::default(), || {
            tries += 1;
            Err::<(), _>(WorkerError::Http {
                operation: "record".into(),
                status: 409,
                message: "attempt is lost".into(),
            })
        });
        assert!(matches!(
            refused,
            Err(WorkerError::Http { status: 409, .. })
        ));
        assert_eq!(tries, 1);

        let expired = daemon.retrying(Duration::ZERO, &Cancellation::default(), || {
            Err::<(), _>(WorkerError::Unreachable("connection refused".into()))
        });
        assert!(matches!(expired, Err(WorkerError::Unreachable(_))));

        let cancellation = Cancellation::default();
        cancellation.cancel();
        let revoked = daemon.retrying(Duration::from_secs(60), &cancellation, || Ok(()));
        assert!(matches!(revoked, Err(WorkerError::Cancelled)));
    }

    #[test]
    fn quarantine_blocks_new_leases_and_survives_supervisor_restart() {
        let dir = tempfile::tempdir().unwrap();
        let worker = daemon(dir.path());
        worker.quarantine(
            "att_stuck",
            &WorkerError::UnstoppableProcess {
                program: "/bin/sleep".into(),
                pid: 123,
            },
        );
        assert!(matches!(
            worker.run_once(),
            Err(WorkerError::Quarantined { .. })
        ));
        let record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(worker.quarantine_path()).unwrap()).unwrap();
        assert_eq!(record["attempt_id"], "att_stuck");
        assert!(matches!(
            daemon(dir.path()).run_once(),
            Err(WorkerError::Quarantined { .. })
        ));
        std::fs::remove_file(worker.quarantine_path()).unwrap();
        // Clearing the file cannot restart the still-running quarantined supervisor.
        assert!(matches!(
            worker.run_once(),
            Err(WorkerError::Quarantined { .. })
        ));
        assert!(daemon(dir.path()).ensure_healthy().is_ok());
    }
}
