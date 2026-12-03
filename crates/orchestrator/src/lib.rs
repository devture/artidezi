// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! The trusted orchestrator core, independent of any transport. An HTTP API and UI will wrap it;
//! the offline test suite drives it directly together with the in-process worker.

mod adaptation_merge;
pub mod attention;
pub mod coverage;
pub mod digests;
pub mod discovery;
mod fix_tasks;
pub mod forges;
mod holds;
mod improvement_fixes;
mod improvement_issues;
pub mod improvements;
pub use improvement_issues::ImprovementReporter;
pub mod ingest;
pub mod maintenance;
pub mod observation;
pub mod prompt;
mod proposal_branch_cleanup;
pub mod publish;
mod recovery;
mod reevaluation;
pub mod secrets;
mod source_ci;
mod source_publish;
mod source_supersession;
pub mod state;
pub mod tasks;

use artidezi_contract::time::Timestamp;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use artidezi_config::Config;
use artidezi_forge::ForgeAdapter;
use artidezi_git::Identity;
use artidezi_store::{ArtifactStore, Db};

#[derive(Debug, thiserror::Error)]
pub enum OrchestratorError {
    #[error(transparent)]
    Store(#[from] artidezi_store::StoreError),
    #[error(transparent)]
    Git(#[from] artidezi_git::GitError),
    #[error("libgit2 error: {0}")]
    Git2(#[from] git2::Error),
    #[error(transparent)]
    Forge(#[from] artidezi_forge::ForgeError),
    #[error(transparent)]
    Resolve(#[from] artidezi_config::resolve::ResolveError),
    #[error("i/o error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{0}")]
    Invalid(String),
    /// The result no longer fits its source or configuration, or needs a permission that another
    /// result may not need. A new source head can be evaluated afresh.
    #[error("{0}")]
    Outdated(String),
    #[error("source head changed from {expected} to {actual}; a fresh evaluation is required")]
    SourceHeadChanged {
        expected: artidezi_contract::common::CommitSha,
        actual: artidezi_contract::common::CommitSha,
    },
    #[error("Approval/merge is waiting for successful current forge checks")]
    WaitingForCi,
    /// Automatic approval/merge found failed checks on the assessed head. The hold is rechecked
    /// and released when that head's checks pass or the source moves to a new head.
    #[error(
        "Current forge checks failed; delivery continues automatically if they pass on this head"
    )]
    ChecksFailed,
    #[error("The forge accepted the merge but its final state is not yet confirmed")]
    MergeUnconfirmed,
}

impl OrchestratorError {
    /// Whether delivery can succeed later without anyone changing anything.
    pub fn is_temporary(&self) -> bool {
        match self {
            Self::Forge(error) => error.is_temporary(),
            Self::Git(artidezi_git::GitError::Temporary(_)) | Self::MergeUnconfirmed => true,
            _ => false,
        }
    }
}

pub type Result<T> = std::result::Result<T, OrchestratorError>;

/// The database copy that file backups rely on, relative to the data directory. Never opened by
/// the orchestrator; restoring means stopping it and moving this file over `artidezi.sqlite`.
pub const SNAPSHOT_PATH: &str = "backup/artidezi.sqlite";
const SNAPSHOT_INTERVAL_SECONDS: i64 = 3600;

pub struct Orchestrator {
    pub config: Config,
    pub db: Db,
    pub artifacts: ArtifactStore,
    caches_root: PathBuf,
    forges: BTreeMap<String, Arc<dyn ForgeAdapter>>,
    bot: Identity,
    last_artifact_cleanup: Timestamp,
    snapshot_path: PathBuf,
    last_snapshot: Option<Timestamp>,
    /// Keeps improvement reporting to one pass at a time; see [`ImprovementReporter`].
    improvement_reporting: Arc<std::sync::Mutex<()>>,
    /// When the reporter last checked each project's improvement rows against the forge.
    improvement_checks: Arc<std::sync::Mutex<BTreeMap<String, Timestamp>>>,
    /// The (target, head) pair at which each open fix PR, by task and number, last merged cleanly,
    /// so that maintenance repeats the conflict check only when one of them moves.
    fix_conflict_checks: BTreeMap<(String, u64), (String, String)>,
    /// The deadline of each improvement reporting pass; see [`ImprovementReporter::deadline`].
    pub improvement_reporting_deadline: std::time::Duration,
    /// How long the reread of a fix task's issue before an effect on its behalf may take inside
    /// the controller operation; past it the effect is postponed like after a temporary failure.
    pub fix_issue_read_deadline: std::time::Duration,
}

impl Orchestrator {
    /// Opens (or creates) the instance's durable state under `data_dir` and wires the given forge
    /// adapters, which must cover every forge named in the configuration.
    pub fn open(
        config: Config,
        data_dir: &Path,
        forges: BTreeMap<String, Box<dyn ForgeAdapter>>,
    ) -> Result<Self> {
        for name in config.forges.keys() {
            if !forges.contains_key(name) {
                return Err(OrchestratorError::Invalid(format!(
                    "no adapter supplied for forge {name}"
                )));
            }
        }
        std::fs::create_dir_all(data_dir).map_err(|source| OrchestratorError::Io {
            path: data_dir.to_owned(),
            source,
        })?;
        // Holds password hashes, private snapshots and logs.
        std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700)).map_err(
            |source| OrchestratorError::Io {
                path: data_dir.to_owned(),
                source,
            },
        )?;
        let db = Db::open(&data_dir.join("artidezi.sqlite"))?;
        let listed: Vec<(&str, &str)> = config
            .worker_pools
            .iter()
            .flat_map(|(pool, definition)| {
                definition
                    .workers
                    .keys()
                    .map(move |id| (pool.as_str(), id.as_str()))
            })
            .collect();
        db.forget_unlisted_workers(&listed)?;
        let artifacts = ArtifactStore::open(data_dir.join("artifacts"))?;
        let bot = Identity {
            name: config.instance.bot_identity.name.clone(),
            email: config.instance.bot_identity.email.clone(),
        };
        let mut orchestrator = Self {
            config,
            db,
            artifacts,
            caches_root: data_dir.join("caches"),
            forges: forges
                .into_iter()
                .map(|(name, adapter)| (name, Arc::from(adapter)))
                .collect(),
            bot,
            last_artifact_cleanup: Timestamp::now(),
            snapshot_path: data_dir.join(SNAPSHOT_PATH),
            last_snapshot: None,
            improvement_reporting: Arc::default(),
            improvement_checks: Arc::default(),
            fix_conflict_checks: BTreeMap::new(),
            improvement_reporting_deadline: improvement_issues::REPORTING_DEADLINE,
            fix_issue_read_deadline: fix_tasks::FIX_ISSUE_READ_DEADLINE,
        };
        orchestrator.adopt_untyped_holds()?;
        // A crash can occur after accepting an upload but before finishing remote publication.
        // Startup itself repeats no remote effect: it schedules a retry where delivery is safe to
        // repeat, and otherwise asks a person.
        use artidezi_store::model::{AttemptState, TaskKind, TaskState};
        for task in orchestrator.db.list_tasks(Some(TaskState::Working))? {
            if task.kind != TaskKind::Renovate
                && let Some(attempt) = orchestrator.db.latest_attempt(&task.id)?
                && attempt.state == AttemptState::Valid
                && !orchestrator.resume_undelivered_run(&task, &attempt)?
                && !orchestrator.schedule_delivery_retry(
                    &task,
                    &attempt,
                    &crate::holds::Interruption::new(crate::holds::RESTARTED),
                )?
            {
                orchestrator.needs_human(
                    &task,
                    &attempt,
                    "Publication interrupted by restart; retry delivery using the validated result",
                )?;
            }
        }
        Ok(orchestrator)
    }

    pub fn forge(&self, name: &str) -> Result<&dyn ForgeAdapter> {
        if let Some(retry_at) = self.db.forge_retry_after(name)?
            && retry_at > Timestamp::now()
        {
            return Err(artidezi_forge::ForgeError::RetryAfter {
                retry_at,
                cause: artidezi_forge::RetryCause::Backoff,
            }
            .into());
        }
        self.forge_adapter(name)
    }

    /// The forge's adapter, for its configured properties only: it ignores any backoff, so use
    /// [`Self::forge`] to call the forge.
    pub(crate) fn forge_adapter(&self, name: &str) -> Result<&dyn ForgeAdapter> {
        self.forges
            .get(name)
            .map(|f| f.as_ref())
            .ok_or_else(|| OrchestratorError::Invalid(format!("unknown forge {name}")))
    }

    /// The forge's client for improvement issue requests of the controller, which only fix tasks'
    /// issue rereads before their effects send: on the improvement lane, like
    /// [`ImprovementReporter`]'s, with every request ending by `deadline`. Task preparation and
    /// fix admission send none; they use the reporting job's stored reads. The requests wait for
    /// the forge's backoff and for their own, which only improvement requests set (see
    /// [`issue_backoff_key`]), so that they never hold up pull request work.
    pub(crate) fn improvement_forge(
        &self,
        name: &str,
        deadline: artidezi_forge::Deadline,
    ) -> Result<Box<dyn artidezi_forge::ImprovementClient + '_>> {
        for key in [name.to_owned(), issue_backoff_key(name)] {
            if let Some(retry_at) = self.db.forge_retry_after(&key)?
                && retry_at > Timestamp::now()
            {
                return Err(artidezi_forge::ForgeError::RetryAfter {
                    retry_at,
                    cause: artidezi_forge::RetryCause::Backoff,
                }
                .into());
            }
        }
        Ok(artidezi_forge::improvement_client(
            self.forge_adapter(name)?,
            deadline,
        ))
    }

    pub(crate) fn persist_forge_backoffs(&self) -> Result<()> {
        for (name, adapter) in &self.forges {
            if let Some(retry_at) = adapter.retry_after() {
                self.db.defer_forge(name, retry_at)?;
            }
            if let Some(retry_at) = adapter.issue_retry_after() {
                self.db.defer_forge(&issue_backoff_key(name), retry_at)?;
            }
        }
        Ok(())
    }

    /// Bare cache for a remote. Rebuildable; the forge stays authoritative.
    pub fn cache(&self, forge: &str, remote: &str) -> Result<artidezi_git::cache::BareCache> {
        open_cache(&self.caches_root, forge, remote)
    }
}

/// Where the backoff of a forge's improvement issue requests is stored, beside the forge's own.
/// Forge names are plain names, so no forge is called this.
pub fn issue_backoff_key(forge: &str) -> String {
    format!("{forge}#issues")
}

pub(crate) fn open_cache(
    caches_root: &Path,
    forge: &str,
    remote: &str,
) -> Result<artidezi_git::cache::BareCache> {
    let safe: String = remote
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Ok(artidezi_git::cache::BareCache::open_or_init(
        &caches_root.join(forge).join(format!("{safe}.git")),
    )?)
}
