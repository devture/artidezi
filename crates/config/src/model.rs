// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;

use artidezi_contract::common::{Outcome, RepositoryAccess};
use artidezi_contract::job::{
    Harness, HarnessSandbox, Limits, NetworkPolicy, RecipeStep, TaggingPolicy,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const CONFIG_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub schema_version: u32,
    pub instance: Instance,
    /// Keyed by endpoint name.
    pub model_endpoints: BTreeMap<String, ModelEndpoint>,
    /// Keyed by pool name.
    pub worker_pools: BTreeMap<String, WorkerPool>,
    /// Keyed by profile name.
    pub agent_profiles: BTreeMap<String, AgentProfile>,
    /// Keyed by forge name.
    pub forges: BTreeMap<String, Forge>,
    /// Keyed by project name.
    pub projects: BTreeMap<String, Project>,
    /// Optional versioned authority for named browser accounts. Current passwords drift in SQLite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_access: Option<UiAccessConfig>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UiAccessConfig {
    pub schema_version: u32,
    /// Keyed by stable user ID. Database users omitted here are disabled at UI startup.
    pub accounts: BTreeMap<String, UiAccountConfig>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UiAccountConfig {
    pub display_name: String,
    /// Bootstrap verifier only. Existing database passwords are never overwritten.
    #[serde(skip_serializing)]
    pub initial_password_hash: String,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub instance_admin: bool,
    #[serde(default)]
    pub grants: BTreeMap<String, UiProjectGrant>,
    /// Where this account's attention digests go. Set by the operator, never by the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// This account's topic on the ntfy server of `instance.notifications.ntfy`, for push digests.
    /// Set by the operator, never by the user. Anyone who can read the topic reads the digests, so
    /// the server must restrict it to this person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ntfy_topic: Option<String>,
}

impl std::fmt::Debug for UiAccountConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UiAccountConfig")
            .field("display_name", &self.display_name)
            .field("initial_password_hash", &"[redacted]")
            .field("disabled", &self.disabled)
            .field("instance_admin", &self.instance_admin)
            .field("grants", &self.grants)
            .field("email", &self.email)
            // A topic name is enough to subscribe where the server lets anyone read it.
            .field("ntfy_topic", &self.ntfy_topic.as_ref().map(|_| "[set]"))
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UiProjectGrant {
    Read,
    Write,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Instance {
    /// Human name of this ArtiDezi instance / trust domain.
    pub name: String,
    /// Identity used for every commit the orchestrator publishes.
    pub bot_identity: BotIdentity,
    /// Local durable directory for the SQLite database and artifact store. Never a network filesystem.
    pub data_dir: String,
    /// Opaque name of the bearer token that authenticates the admin API (task creation, revisions).
    pub admin_token_ref: String,
    /// Opt-in expiry of completed tasks' frozen repository inputs and unreferenced artifacts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_retention: Option<ArtifactRetention>,
    /// Resource limits on worker uploads and Git bundle ingestion.
    #[serde(default)]
    pub limits: InstanceLimits,
    /// When problems appear on the Attention page.
    #[serde(default, skip_serializing_if = "InstanceAttention::is_default")]
    pub attention: InstanceAttention,
    /// Browser-facing root URL of the web UI, such as `https://artidezi.example.com`. Messages
    /// link to it; email notifications require it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_base_url: Option<String>,
    /// Outbound messages about attention items. Absent: nothing is sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notifications: Option<Notifications>,
}

/// Channels that deliver attention digests.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Notifications {
    /// Email digests through an SMTP server. Recipients are each account's `email` in `ui_access`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<EmailNotifications>,
    /// Push digests through an ntfy server. Topics are each account's `ntfy_topic` in `ui_access`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ntfy: Option<NtfyNotifications>,
}

/// An ntfy server (<https://ntfy.sh/>) that publishes push digests to the accounts' topics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NtfyNotifications {
    /// Root URL of the server, such as `https://ntfy.example.com`. Plain `http` only for a server
    /// on a loopback address.
    pub base_url: String,
    /// Opaque secret-file name holding an access token, sent as a bearer token. Use this or
    /// `username` and `password_ref`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_ref: Option<String>,
    /// Login for basic authentication; requires `password_ref`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Opaque secret-file name holding the password of `username`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_ref: Option<String>,
    /// Items listed in one push message; the rest are summarized as "N more". Messages are also
    /// kept under ntfy's size limit.
    #[serde(default = "default_ntfy_max_items_per_message")]
    pub max_items_per_message: u32,
    /// Limit for one publish request, at most 120 seconds.
    #[serde(default = "default_ntfy_timeout_seconds")]
    pub timeout_seconds: u32,
}

fn default_ntfy_max_items_per_message() -> u32 {
    10
}

fn default_ntfy_timeout_seconds() -> u32 {
    30
}

/// The most items one push message may list.
pub const MAX_NTFY_ITEMS_PER_MESSAGE: u32 = 50;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EmailNotifications {
    pub smtp: Smtp,
    /// Sender address of every digest.
    pub from_address: String,
    /// Sender display name; defaults to `ArtiDezi`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_name: Option<String>,
    /// Items listed in one message; the rest are summarized as "N more on the Attention page".
    #[serde(default = "default_max_items_per_message")]
    pub max_items_per_message: u32,
}

fn default_max_items_per_message() -> u32 {
    50
}

/// The most items one message may list.
pub const MAX_ITEMS_PER_MESSAGE: u32 = 500;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Smtp {
    pub host: String,
    pub port: u16,
    pub tls: SmtpTls,
    /// Login for SMTP authentication; requires `password_ref`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Opaque secret-file name holding the SMTP password; requires `username`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_ref: Option<String>,
    /// Limit for connecting and each SMTP command.
    #[serde(default = "default_smtp_timeout_seconds")]
    pub timeout_seconds: u32,
}

fn default_smtp_timeout_seconds() -> u32 {
    30
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SmtpTls {
    /// TLS from the first byte, usually port 465.
    Tls,
    /// Plain connection upgraded with STARTTLS, which is required; usually port 587.
    Starttls,
    /// No encryption. Only for a relay on the same host; credentials are refused unless the host
    /// is a loopback address.
    None,
}

/// Attention page settings of the instance.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct InstanceAttention {
    pub grace: AttentionGrace,
    /// Forge reads that watch people's activity and updater health in discovery repositories.
    pub observation: AttentionObservation,
}

impl InstanceAttention {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// How long a problem lasts before it appears on the Attention page, per kind. A problem that ends
/// sooner is never shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct AttentionGrace {
    /// Something only a person can move on: a question, a review, a merge or a used-up budget.
    pub decision_seconds: u32,
    /// Automatic retries and waits that have not recovered by themselves.
    pub stuck_seconds: u32,
    /// Instance problems shown to administrators, such as no worker serving waiting work.
    pub system_seconds: u32,
    /// Activity from people: a new issue or pull request, a reply on an updater's pull request.
    /// Someone who answers within this time keeps it off the page.
    pub people_seconds: u32,
}

impl Default for AttentionGrace {
    fn default() -> Self {
        Self {
            decision_seconds: 900,
            stuck_seconds: 86_400,
            system_seconds: 1_800,
            people_seconds: 3_600,
        }
    }
}

/// How ArtiDezi observes the repositories that projects discover pull requests in. Observation
/// only reads the forge; nothing it sees starts work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct AttentionObservation {
    /// How often each watched repository's issue, pull request and comment listings are refreshed.
    pub interval_seconds: u32,
    /// How often a complete listing of open threads replaces the incremental one, to catch what
    /// incremental listings miss.
    pub full_reconciliation_seconds: u32,
    /// A thread whose author has waited this many days without a reply from another person is
    /// listed as waiting for a reply.
    pub unanswered_days: u32,
    /// How often the Renovate Dependency Dashboard of each repository is checked.
    pub renovate_interval_seconds: u32,
    /// Renovate counts as not running when its dashboard has not changed for this many days.
    pub renovate_stale_days: u32,
}

impl Default for AttentionObservation {
    fn default() -> Self {
        Self {
            interval_seconds: 600,
            full_reconciliation_seconds: 86_400,
            unanswered_days: 3,
            renovate_interval_seconds: 21_600,
            renovate_stale_days: 30,
        }
    }
}

/// The longest day count accepted for observation thresholds.
pub const MAX_OBSERVATION_DAYS: u32 = 365;

/// The shortest observation interval accepted, so that a typo cannot hammer a forge.
pub const MIN_OBSERVATION_INTERVAL_SECONDS: u32 = 60;

/// A project's own grace periods; unset ones use the instance's.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectAttention {
    pub grace: ProjectAttentionGrace,
    /// Which observation-only items this project's discovery repositories produce.
    pub observe: ProjectObservation,
    /// Overrides `instance.attention.observation.unanswered_days`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unanswered_days: Option<u32>,
}

/// Observation-only signals of a project, all on by default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectObservation {
    /// From people: new, reopened and ready-for-review threads, replies on bot pull requests,
    /// pull requests from bots that no handler covers and threads waiting for a reply.
    pub people: bool,
    /// Renovate health from each repository's Dependency Dashboard.
    pub renovate: bool,
}

impl Default for ProjectObservation {
    fn default() -> Self {
        Self {
            people: true,
            renovate: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectAttentionGrace {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_seconds: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stuck_seconds: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub people_seconds: Option<u32>,
}

/// The longest grace period accepted, 90 days.
pub const MAX_ATTENTION_GRACE_SECONDS: u32 = 90 * 86_400;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct InstanceLimits {
    /// Largest single artifact a worker may upload.
    pub max_upload_bytes: u64,
    /// Total size of all artifacts uploaded for one attempt.
    pub max_attempt_upload_bytes: u64,
    /// Uploads received at once. Further uploads wait for a free slot.
    pub max_concurrent_uploads: u32,
    /// Worker results inspected at once per worker pool. Further results wait for a free slot.
    pub max_concurrent_inspections: u32,
    /// Largest Git bundle accepted from a worker.
    pub max_bundle_bytes: u64,
    /// Time limit for all Git work on one worker result.
    pub git_fetch_timeout_seconds: u32,
}

impl Default for InstanceLimits {
    fn default() -> Self {
        Self {
            max_upload_bytes: 1024 * 1024 * 1024,
            max_attempt_upload_bytes: 4 * 1024 * 1024 * 1024,
            max_concurrent_uploads: 4,
            max_concurrent_inspections: 2,
            max_bundle_bytes: 512 * 1024 * 1024,
            git_fetch_timeout_seconds: 300,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRetention {
    pub completed_task_bundle_retention_seconds: u32,
    pub orphan_grace_seconds: u32,
    pub cleanup_interval_seconds: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BotIdentity {
    pub name: String,
    pub email: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelEndpoint {
    pub provider: ModelProvider,
    /// Provider-specific auth mode; see [`ModelProvider::auth_modes`].
    pub auth_mode: String,
    /// Opaque name resolved by the deployment secret mechanism on the worker.
    pub credential_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelProvider {
    Openai,
    Anthropic,
    /// No model at all; used by the scripted fake harness.
    None,
}

impl ModelProvider {
    pub fn auth_modes(self) -> &'static [&'static str] {
        match self {
            Self::Openai => &[
                "chatgpt_login",
                "openai_api_key",
                "openai_workload_identity",
            ],
            Self::Anthropic => &[
                "claude_subscription_token",
                "anthropic_api_key",
                "anthropic_workload_identity",
            ],
            Self::None => &["none"],
        }
    }

    pub fn serves(self, harness: Harness) -> bool {
        matches!(
            (self, harness),
            (Self::Openai, Harness::Codex)
                | (Self::Openai, Harness::Pi)
                | (Self::Anthropic, Harness::Claude)
                | (Self::None, Harness::Fake)
        )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerPool {
    /// Opt-in reruns of lost, unreported execution. Recipes must tolerate overlapping execution.
    #[serde(default)]
    pub lost_attempt_retries: u32,
    /// Opt-in retries of explicit terminal model capacity/rate/transport failures (Codex, Claude Code).
    #[serde(default)]
    pub transient_failure_retries: u32,
    pub harness_sandbox: HarnessSandbox,
    /// Harnesses the pool's workers are provisioned with. The supervisor still advertises the exact
    /// installed versions; this declares intent so profiles can be validated offline.
    pub harnesses: Vec<Harness>,
    /// The workers allowed to serve this pool, by `worker_id`. This list is authoritative: a worker
    /// removed from it is rejected and forgotten.
    pub workers: BTreeMap<String, PoolWorker>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PoolWorker {
    /// Opaque name of the worker's pre-shared bearer token. It only permits leasing, heartbeats and
    /// uploads as this worker; assume a full-access job can steal it.
    pub token_ref: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentProfile {
    pub harness: Harness,
    pub harness_version_constraint: String,
    pub model: String,
    #[serde(default)]
    pub model_settings: BTreeMap<String, serde_json::Value>,
    /// Name of an entry in `model_endpoints`.
    pub model_endpoint: String,
    /// Name of an entry in `worker_pools`.
    pub worker_pool: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Forge {
    pub provider: ForgeProvider,
    pub api_base_url: String,
    /// Browser-facing root when it differs from the controller's API/network address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_base_url: Option<String>,
    /// Opaque secret-file name: a GitHub App PEM private key, or a Forgejo token.
    pub credential_ref: String,
    /// Login of the identity ArtiDezi publishes as, for author checks and self-recognition.
    pub bot_login: String,
    /// Other accounts that act automatically on this forge, such as `renovate`, compared ignoring
    /// case. Attention treats them as bots, not people. GitHub marks App accounts itself; Forgejo
    /// and Gitea have no such mark, so list updater accounts there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub automation_logins: Vec<String>,
    /// One GitHub App installation per forge binding. GitHub currently permits dry runs only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_app: Option<GithubApp>,
}

/// An API base URL in the form that identifies its forge instance: scheme and host lowercased,
/// the port as a number without leading zeros, the scheme's default port (443 for `https`, 80 for
/// `http`) dropped and no trailing slash. The
/// path keeps its case, since forges may tell paths apart by it. Equivalent spellings of one URL
/// give the same form; compare instances with [`same_api_base_url`].
pub fn canonical_api_base_url(url: &str) -> String {
    let url = url.trim();
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.trim_end_matches('/').into();
    };
    let scheme = scheme.to_ascii_lowercase();
    let (authority, path) = rest
        .find(['/', '?', '#'])
        .map_or((rest, ""), |end| rest.split_at(end));
    let (userinfo, host_port) = match authority.rsplit_once('@') {
        Some((userinfo, host_port)) => (Some(userinfo), host_port),
        None => (None, authority),
    };
    // A colon inside an IPv6 literal's brackets is not a port separator.
    let (host, port) = match host_port.rfind(':') {
        Some(colon) if !host_port[colon..].contains(']') => {
            (&host_port[..colon], Some(&host_port[colon + 1..]))
        }
        _ => (host_port, None),
    };
    let default_port = match scheme.as_str() {
        "https" => Some(443),
        "http" => Some(80),
        _ => None,
    };
    // A port is a number: `0443` is port 443. One that is not a number is kept as written.
    let port = port.filter(|port| !port.is_empty()).map(|port| {
        port.parse::<u16>()
            .map_or_else(|_| (None, port.to_owned()), |n| (Some(n), n.to_string()))
    });
    let mut canonical = format!("{scheme}://");
    if let Some(userinfo) = userinfo {
        canonical.push_str(userinfo);
        canonical.push('@');
    }
    canonical.push_str(&host.to_ascii_lowercase());
    if let Some((_, port)) = port.filter(|(number, _)| number.is_none() || *number != default_port)
    {
        canonical.push(':');
        canonical.push_str(&port);
    }
    canonical.push_str(path.trim_end_matches('/'));
    canonical
}

/// Whether two bot logins name the same account. Forge logins ignore case, so a login whose case
/// changed in the configuration still names the account an instance was resolved with.
pub fn same_bot_login(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// Whether two API base URLs name the same forge instance; see [`canonical_api_base_url`].
pub fn same_api_base_url(a: &str, b: &str) -> bool {
    canonical_api_base_url(a) == canonical_api_base_url(b)
}

impl Forge {
    /// Browser-facing root without a trailing slash.
    pub fn web_root(&self) -> &str {
        match (&self.web_base_url, self.provider) {
            (Some(url), _) => url.trim_end_matches('/'),
            (None, ForgeProvider::Github) => "https://github.com",
            (None, _) => self.api_base_url.trim_end_matches('/'),
        }
    }

    /// The browser page of an issue or pull request of `remote`. GitHub shows pull requests under
    /// `/pull/`, Forgejo and Gitea under `/pulls/`; issues are under `/issues/` on all of them.
    pub fn thread_web_url(&self, remote: &str, number: u64, pull_request: bool) -> String {
        let path = match (pull_request, self.provider) {
            (false, _) => "issues",
            (true, ForgeProvider::Github) => "pull",
            (true, ForgeProvider::Forgejo | ForgeProvider::Fake) => "pulls",
        };
        format!("{}/{remote}/{path}/{number}", self.web_root())
    }

    /// The browser page of a file of `remote` at `commit`, at `line` when given. Each path
    /// segment is percent-encoded, so the path cannot leave the link.
    pub fn file_web_url(
        &self,
        remote: &str,
        commit: &str,
        path: &str,
        line: Option<u64>,
    ) -> String {
        let path = path
            .split('/')
            .map(|segment| {
                segment
                    .bytes()
                    .map(|byte| {
                        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                            char::from(byte).to_string()
                        } else {
                            format!("%{byte:02X}")
                        }
                    })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("/");
        let tree = match self.provider {
            ForgeProvider::Github => "blob",
            ForgeProvider::Forgejo | ForgeProvider::Fake => "src/commit",
        };
        let url = format!("{}/{remote}/{tree}/{commit}/{path}", self.web_root());
        match line {
            Some(line) => format!("{url}#L{line}"),
            None => url,
        }
    }

    /// Whether `login` is ArtiDezi itself or a configured automation account.
    pub fn automation_login(&self, login: &str) -> bool {
        same_bot_login(login, &self.bot_login)
            || self
                .automation_logins
                .iter()
                .any(|known| known.eq_ignore_ascii_case(login))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GithubApp {
    pub client_id: String,
    pub installation_id: u64,
    /// Exact owning account of this installation, not the account that registered the App.
    pub account: String,
}

impl Config {
    /// Every configured project can receive an explicitly submitted one-off task. Publication
    /// permissions remain enforced later by the project's effects and repository access policy.
    pub fn manual_tasks_available(&self, project: &Project) -> bool {
        let _ = project;
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ForgeProvider {
    Github,
    Forgejo,
    /// In-process fake used by the offline test suite.
    Fake,
}

impl ForgeProvider {
    /// The provider's configuration name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Forgejo => "forgejo",
            Self::Fake => "fake",
        }
    }

    /// Whether this provider's adapter can open, comment on and close improvement issues.
    /// Exhaustive, so that a new provider has to decide.
    pub fn writes_issues(self) -> bool {
        match self {
            Self::Github | Self::Forgejo | Self::Fake => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    /// Discovery-only: retain the assessment and patches locally, with no forge writes.
    Shadow,
    MergeRequest,
    MergeRequestWithAutomerge,
    DirectPushFastForward,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Project {
    /// Short human-facing explanation of the project and its repository relationships.
    pub description: String,
    /// Trusted guidance supplied to the agent for every task in this project.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent_instructions: String,
    pub default_agent_profile: String,
    pub allowed_agent_profiles: Vec<String>,
    pub default_delivery_mode: DeliveryMode,
    pub allowed_delivery_modes: Vec<DeliveryMode>,
    /// Tags a worker must advertise to run this project's tasks. Until one does, tasks stay
    /// unschedulable. Tags route work only; separate trust with worker pools.
    #[serde(default)]
    pub required_worker_tags: Vec<String>,
    /// Publish agent-authored merge requests as drafts. Test configurations set this to true.
    pub draft_merge_requests: bool,
    pub network: NetworkPolicy,
    pub limits: Limits,
    pub effects: Effects,
    /// Keyed by repository id.
    pub repositories: BTreeMap<String, Repository>,
    /// Absent means no automatic discovery. Unmatched PRs are always ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_requests: Option<PullRequestDiscovery>,
    /// Attention page settings that differ from the instance's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention: Option<ProjectAttention>,
    /// Improvement issues and fix PRs for debt that assessments notice. Absent means off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub improvements: Option<Improvements>,
}

/// How assessments of this project report debt next to their verdict. Applies to every `assess`
/// handler: `dry_run` handlers only record proposed issues, `publish` handlers open them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Improvements {
    pub level: artidezi_contract::improvements::ImprovementLevel,
    /// Fix tasks and fix PRs open at once (1 to 20).
    pub max_open_fix_prs: u32,
    /// Runaway guard: an assessment reporting more findings has them all rejected (1 to 50).
    #[serde(default = "default_max_issues_per_review")]
    pub max_issues_per_review: u32,
    /// The one label of ArtiDezi's improvement issues.
    #[serde(default = "default_improvement_label")]
    pub label: String,
    /// `read_only` repositories of the project that may receive issues, which ArtiDezi never fixes.
    #[serde(default)]
    pub report_repositories: Vec<String>,
    /// Trusted guidance added to the level's prompt section. Cannot widen authority.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instructions: String,
}

fn default_max_issues_per_review() -> u32 {
    20
}

fn default_improvement_label() -> String {
    "artidezi-improvement".to_owned()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PullRequestDiscovery {
    pub poll_interval_seconds: u32,
    pub settle_seconds: u32,
    pub max_runs_per_pull_request: u32,
    pub max_active_tasks: u32,
    pub repositories: Vec<String>,
    /// Explicit project ceiling for sending selected CI log text to the model and durable store.
    #[serde(default)]
    pub ci_log_context: PullRequestCiLogContext,
    /// What ArtiDezi tries again by itself before asking a person.
    #[serde(default, skip_serializing_if = "Retries::is_default")]
    pub retries: Retries,
    pub handlers: Vec<PullRequestHandler>,
    /// Source code of applications that this project deploys, by the name of its checkout. Each
    /// is given to the agent only for pull requests whose title matches, whatever their handler.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub app_sources: BTreeMap<String, AppSource>,
}

/// A read-only repository that assessments of matching pull requests get, with its tags.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppSource {
    /// Regular expression matched against the forge title.
    pub title_regex: String,
    /// Name of an entry in `forges`.
    pub forge: String,
    /// Forge-specific repository path, for example `owner/name`.
    pub remote: String,
    /// The branch that is checked out.
    pub branch: String,
}

impl PullRequestDiscovery {
    /// The app sources that an assessment of a pull request with this title needs.
    pub fn app_sources_for<'a>(
        &'a self,
        title: &'a str,
    ) -> impl Iterator<Item = (&'a String, &'a AppSource)> {
        self.app_sources.iter().filter(move |(_, app)| {
            regex::Regex::new(&app.title_regex).is_ok_and(|regex| regex.is_match(title))
        })
    }
}

/// Automatic retries. They neither count against `max_runs_per_pull_request` nor skip any gate.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Retries {
    /// Evaluating again after the agent reported a temporary blocker.
    pub retry_later: PostponedRetries,
    /// Evaluating again after a run that broke, or produced no acceptable result.
    pub failed: EvaluationRetries,
    /// Evaluating a held change again because its target moved or it was merely rebased.
    pub target_change: EvaluationRetries,
    /// Delivering a validated result again after a temporary forge or Git failure, or a restart.
    pub delivery: DeliveryRetries,
}

impl Retries {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Evaluations of one change, counted until the change itself differs. `max: 0` turns them off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct EvaluationRetries {
    pub max: u32,
    pub initial_delay_seconds: u32,
}

impl Default for EvaluationRetries {
    fn default() -> Self {
        Self {
            max: 1,
            initial_delay_seconds: 3600,
        }
    }
}

/// Delivery retries of one validated result. `max: 0` asks a person right away.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct DeliveryRetries {
    pub max: u32,
    pub initial_delay_seconds: u32,
    pub multiplier: u32,
    pub max_delay_seconds: u32,
}

impl Default for DeliveryRetries {
    fn default() -> Self {
        Self {
            max: 8,
            initial_delay_seconds: 120,
            multiplier: 2,
            max_delay_seconds: 3600,
        }
    }
}

impl DeliveryRetries {
    /// The wait before a retry, given how many were used before it.
    pub fn delay_seconds(&self, used: u32) -> u32 {
        growing_delay(
            self.initial_delay_seconds,
            self.multiplier,
            self.max_delay_seconds,
            used,
        )
    }
}

/// Evaluations of one change after the agent reported a temporary blocker, counted until the change
/// itself differs. With `max: 0`, jobs don't offer the `retry_later` outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PostponedRetries {
    pub max: u32,
    pub initial_delay_seconds: u32,
    pub multiplier: u32,
    pub max_delay_seconds: u32,
    /// For blockers that the agent expects to take longer.
    pub slow: SlowRetries,
}

/// Evaluations of a change that waits for something slow. Unlike the others, they are counted
/// until a person acts, so that updates of the change cannot extend the wait forever.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SlowRetries {
    pub max: u32,
    pub initial_delay_seconds: u32,
    pub multiplier: u32,
    pub max_delay_seconds: u32,
    /// A fixed interval. When set, it replaces the growing delays.
    #[serde(rename = "delay_seconds", skip_serializing_if = "Option::is_none")]
    pub fixed_delay_seconds: Option<u32>,
}

impl Default for SlowRetries {
    fn default() -> Self {
        Self {
            max: 6,
            initial_delay_seconds: 86_400,
            multiplier: 2,
            max_delay_seconds: 604_800,
            fixed_delay_seconds: None,
        }
    }
}

impl SlowRetries {
    /// The wait before a retry, given how many were used before it.
    pub fn delay_seconds(&self, used: u32) -> u32 {
        self.fixed_delay_seconds.unwrap_or_else(|| {
            growing_delay(
                self.initial_delay_seconds,
                self.multiplier,
                self.max_delay_seconds,
                used,
            )
        })
    }
}

impl Default for PostponedRetries {
    fn default() -> Self {
        Self {
            max: 4,
            initial_delay_seconds: 3600,
            multiplier: 3,
            max_delay_seconds: 86_400,
            slow: SlowRetries::default(),
        }
    }
}

impl PostponedRetries {
    /// The wait before a retry, given how many were used before it.
    pub fn delay_seconds(&self, used: u32) -> u32 {
        growing_delay(
            self.initial_delay_seconds,
            self.multiplier,
            self.max_delay_seconds,
            used,
        )
    }
}

fn growing_delay(initial: u32, multiplier: u32, max: u32, used: u32) -> u32 {
    multiplier
        .checked_pow(used)
        .and_then(|factor| initial.checked_mul(factor))
        .unwrap_or(max)
        .min(max)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PullRequestCiLogContext {
    #[serde(default)]
    pub permitted: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PullRequestHandler {
    pub id: String,
    /// Optional profile for this PR class; otherwise the project's default is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_profile: Option<String>,
    /// Dry run is the default; source actions require a separate explicit opt-in.
    #[serde(default)]
    pub mode: PullRequestMode,
    /// Action after an unchanged verdict and successful current forge checks.
    #[serde(default)]
    pub safe_verdict_action: SafeVerdictAction,
    /// Which current forge check states let `safe_verdict_action` approve or merge.
    #[serde(default, skip_serializing_if = "SafeVerdictChecks::is_passing")]
    pub safe_verdict_checks: SafeVerdictChecks,
    /// What happens to ArtiDezi's own adaptation PRs for this handler's sources.
    #[serde(default, skip_serializing_if = "AdaptationAction::is_review")]
    pub adaptation_action: AdaptationAction,
    /// What happens when an assessed source no longer merges cleanly into its current target.
    #[serde(default, skip_serializing_if = "TargetConflicts::is_wait_for_rebase")]
    pub target_conflicts: TargetConflicts,
    /// Exact forge logins. A handler names its authors with exactly one of `authors`,
    /// `author_regex` or an explicit `catch_all: true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authors: Option<Vec<String>>,
    /// Regular expression that must match the complete forge login, ignoring case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_regex: Option<String>,
    /// Optional regular expression matched against the complete forge title after the author.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_regex: Option<String>,
    #[serde(default)]
    pub catch_all: bool,
    pub action: PullRequestAction,
    /// Wait for every visible check to finish before assessment; an empty check set is ready
    /// after the source-head settle window. Defaults to true.
    #[serde(default = "default_wait_for_checks_to_finish")]
    pub wait_for_checks_to_finish: bool,
    pub require_successful_checks: bool,
    /// Optional point-in-time CI context frozen into the task for the agent. This does not alter
    /// intake or publication gates.
    #[serde(default, skip_serializing_if = "PullRequestCiContext::is_empty")]
    pub ci_context: PullRequestCiContext,
    pub instructions: String,
}

fn default_wait_for_checks_to_finish() -> bool {
    true
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PullRequestCiContext {
    /// Include all provider-reported commit status and check-run names/states.
    #[serde(default)]
    pub results: bool,
    /// Automatically include bounded excerpts for failed GitHub or Forgejo Actions jobs at the
    /// source head.
    #[serde(default)]
    pub logs: bool,
}

impl PullRequestCiContext {
    fn is_empty(&self) -> bool {
        !self.results && !self.logs
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestMode {
    #[default]
    DryRun,
    Publish,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestAction {
    Assess,
    Ignore,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SafeVerdictAction {
    #[default]
    Comment,
    Approve,
    /// Approve, then request an immediate merge commit, subject to forge rules.
    Merge,
}

impl SafeVerdictAction {
    pub fn is_comment(&self) -> bool {
        *self == Self::Comment
    }
}

/// The forge check states under which a source approval or merge may proceed. Running checks
/// always wait and failed checks always block; an all-skipped set never qualifies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SafeVerdictChecks {
    /// Checks must have been reported for the head and passed.
    #[default]
    Passing,
    /// Also proceed when the forge reports no checks at all for the head, relying on the
    /// assessment alone. For repositories without CI.
    PassingOrNone,
}

impl SafeVerdictChecks {
    pub fn is_passing(&self) -> bool {
        *self == Self::Passing
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AdaptationAction {
    /// A person reviews and merges each adaptation PR.
    #[default]
    Review,
    /// Merge each adaptation PR with a merge commit once its checks pass, unless anyone requests
    /// changes or the source moves.
    Merge,
}

impl AdaptationAction {
    pub fn is_review(&self) -> bool {
        *self == Self::Review
    }
}

/// Handling of a source head that conflicts with the current target branch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TargetConflicts {
    /// Start no evaluation for that head and wait for its author or updater to rebase it. The
    /// controller checks with an in-memory merge before any model run; explicit resume or task
    /// feedback still evaluates the conflicting head.
    #[default]
    WaitForRebase,
    /// Evaluate the conflicting head; the agent may propose a conflict-resolved adaptation.
    Adapt,
}

impl TargetConflicts {
    pub fn is_wait_for_rebase(&self) -> bool {
        *self == Self::WaitForRebase
    }
}

/// Compiles an `author_regex` the way handlers apply it: anchored to the whole login and
/// case-insensitive, like forge logins themselves.
pub fn author_pattern(pattern: &str) -> Result<regex::Regex, regex::Error> {
    regex::RegexBuilder::new(&format!("^(?:{pattern})$"))
        .case_insensitive(true)
        .build()
}

impl PullRequestHandler {
    pub fn matches_author(&self, author: &str) -> bool {
        self.catch_all
            || self.authors.as_ref().is_some_and(|authors| {
                authors
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(author))
            })
            || self
                .author_regex
                .as_ref()
                .is_some_and(|pattern| author_pattern(pattern).is_ok_and(|r| r.is_match(author)))
    }

    pub fn matches_pull_request(&self, author: &str, title: &str) -> bool {
        let author_matches = self.matches_author(author);
        author_matches
            && self.title_regex.as_ref().is_none_or(|pattern| {
                regex::Regex::new(pattern).is_ok_and(|regex| regex.is_match(title))
            })
    }
}

/// Effects the orchestrator may perform for this project. Another bot's own automerge rules are not
/// duplicated here; these only grant what ArtiDezi itself may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Effects {
    /// Permit a merge handler to merge an untouched pull request from one of its authors after an
    /// unchanged verdict and forge checks.
    /// Configurations and stored task policies written before the rename use the old name.
    #[serde(alias = "merge_renovate_merge_request_on_safe_verdict")]
    pub merge_source_merge_request_on_safe_verdict: bool,
    /// Publish agent-authored superseding changes (subject to the delivery mode).
    pub publish_adaptation_merge_requests: bool,
    /// Permit a handler with `adaptation_action: merge` to merge ArtiDezi's own adaptation PRs
    /// once their checks pass. Absent in configurations and task policies that predate it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub merge_adaptation_merge_requests: bool,
    /// Permit this project's explicit manual tasks to publish GitHub merge requests.
    ///
    /// GitHub publication remains disabled by default. Source PR assessments have their
    /// separate handler-level authority checks.
    #[serde(default)]
    pub allow_manual_github_publication: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Repository {
    /// Name of an entry in `forges`.
    pub forge: String,
    /// Forge-specific repository path, for example `owner/name`.
    pub remote: String,
    /// Snapshot source and, for read_write repositories, the publication target.
    pub branch: String,
    pub description: String,
    pub agent_access: RepositoryAccess,
    #[serde(default)]
    pub setup_recipe: Vec<RecipeStep>,
    #[serde(default)]
    pub verification_recipe: Vec<RecipeStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_paths: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tagging: Option<TaggingPolicy>,
}

impl Config {
    /// The grace periods that apply to a project's items; `None` gives the instance's.
    pub fn attention_grace(&self, project: Option<&str>) -> AttentionGrace {
        let mut grace = self.instance.attention.grace;
        if let Some(own) = project
            .and_then(|name| self.projects.get(name))
            .and_then(|project| project.attention.as_ref())
        {
            if let Some(seconds) = own.grace.decision_seconds {
                grace.decision_seconds = seconds;
            }
            if let Some(seconds) = own.grace.stuck_seconds {
                grace.stuck_seconds = seconds;
            }
            if let Some(seconds) = own.grace.people_seconds {
                grace.people_seconds = seconds;
            }
        }
        grace
    }

    /// Days a thread's author waits without a reply before the thread is listed.
    pub fn unanswered_days(&self, project: &str) -> u32 {
        self.projects
            .get(project)
            .and_then(|project| project.attention.as_ref())
            .and_then(|attention| attention.unanswered_days)
            .unwrap_or(self.instance.attention.observation.unanswered_days)
    }

    /// The observation-only signals a project asked for.
    pub fn observation_of(&self, project: &str) -> ProjectObservation {
        self.projects
            .get(project)
            .and_then(|project| project.attention.as_ref())
            .map(|attention| attention.observe)
            .unwrap_or_default()
    }
}

impl Project {
    /// Outcomes that make sense for a manual task in this project.
    pub fn manual_task_outcomes(&self) -> Vec<Outcome> {
        let mut outcomes = vec![Outcome::NeedsHuman, Outcome::Failed];
        if self
            .repositories
            .values()
            .any(|r| r.agent_access == RepositoryAccess::ReadWrite)
        {
            outcomes.insert(0, Outcome::Proposal);
        }
        outcomes
    }

    /// Repository IDs that may receive improvement issues, whatever the handlers' modes: the
    /// `read_write` repositories and the `report_repositories`. Empty without improvements.
    pub fn improvement_issue_repositories(&self) -> std::collections::BTreeSet<&str> {
        let Some(improvements) = &self.improvements else {
            return Default::default();
        };
        self.repositories
            .iter()
            .filter(|(_, r)| r.agent_access == RepositoryAccess::ReadWrite)
            .map(|(id, _)| id.as_str())
            .chain(improvements.report_repositories.iter().map(String::as_str))
            .filter(|id| self.repositories.contains_key(*id))
            .collect()
    }

    /// Repository IDs where current configuration grants writing improvement issues: those that
    /// may receive them, while at least one assessing handler publishes. This is the only source
    /// of issue-write authority; frozen task policy never adds to it.
    pub fn improvement_issue_write_repositories(&self) -> std::collections::BTreeSet<&str> {
        let publishes = self.pull_requests.as_ref().is_some_and(|discovery| {
            discovery.handlers.iter().any(|handler| {
                handler.mode == PullRequestMode::Publish
                    && handler.action == PullRequestAction::Assess
            })
        });
        if publishes {
            self.improvement_issue_repositories()
        } else {
            Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_base_urls_compare_by_their_canonical_form() {
        for (url, canonical) in [
            (
                "https://forge.example.org/api/v1",
                "https://forge.example.org/api/v1",
            ),
            (
                "https://forge.example.org/api/v1/",
                "https://forge.example.org/api/v1",
            ),
            (
                "HTTPS://Forge.Example.ORG:443/api/v1",
                "https://forge.example.org/api/v1",
            ),
            ("http://Forge.example.org:80/", "http://forge.example.org"),
            (
                "http://forge.example.org:443",
                "http://forge.example.org:443",
            ),
            (
                "https://forge.example.org:80",
                "https://forge.example.org:80",
            ),
            (
                "https://forge.example.org:8443/Git/",
                "https://forge.example.org:8443/Git",
            ),
            ("https://[2001:DB8::1]:443/api", "https://[2001:db8::1]/api"),
            ("https://[2001:db8::1]/api", "https://[2001:db8::1]/api"),
            ("https://api.github.com", "https://api.github.com"),
            (
                "https://forge.example.org:0443/api",
                "https://forge.example.org/api",
            ),
            (
                "https://forge.example.org:00443",
                "https://forge.example.org",
            ),
            (
                "http://forge.example.org:080/api",
                "http://forge.example.org/api",
            ),
            (
                "http://forge.example.org:0443",
                "http://forge.example.org:443",
            ),
            (
                "https://forge.example.org:08443/api",
                "https://forge.example.org:8443/api",
            ),
            (
                "https://[2001:db8::1]:0443/api",
                "https://[2001:db8::1]/api",
            ),
        ] {
            assert_eq!(canonical_api_base_url(url), canonical, "{url}");
        }
        assert!(same_api_base_url(
            "https://forge.example.org/api/v1",
            "HTTPS://FORGE.example.org:443/api/v1/"
        ));
        for spelling in ["https://h/api", "https://h:443/api", "https://h:0443/api"] {
            for other in ["https://h/api", "https://h:443/api", "https://h:0443/api"] {
                assert!(same_api_base_url(spelling, other), "{spelling} {other}");
            }
        }
        for spelling in ["http://h/api", "http://h:80/api", "http://h:080/api"] {
            for other in ["http://h/api", "http://h:80/api", "http://h:0080/api"] {
                assert!(same_api_base_url(spelling, other), "{spelling} {other}");
            }
        }
        for (a, b) in [
            (
                "https://forge.example.org/api/v1",
                "https://forge.example.org/API/v1",
            ),
            ("https://forge.example.org", "http://forge.example.org"),
            (
                "https://forge.example.org",
                "https://forge.example.org:8443",
            ),
            ("https://forge.example.org", "https://other.example.org"),
            (
                "https://forge.example.org",
                "https://forge.example.org:0080",
            ),
            (
                "https://forge.example.org:8443",
                "https://forge.example.org:0844",
            ),
            (
                "https://forge.example.org/api/v1",
                "https://forge.example.org/api",
            ),
        ] {
            assert!(!same_api_base_url(a, b), "{a} {b}");
        }
    }
}
