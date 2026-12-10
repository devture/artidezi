// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Builds forge adapters from configuration plus secrets.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use artidezi_config::Config;
use artidezi_config::model::{
    AdaptationAction, ForgeProvider, PullRequestHandler, PullRequestMode, SafeVerdictAction,
    SafeVerdictChecks, author_pattern,
};
use artidezi_forge::fake::FakeForge;
use artidezi_forge::forgejo::ForgejoForge;
use artidezi_forge::github::{GithubAppIdentity, GithubForge};
use artidezi_forge::{
    ForgeAdapter, IssueWriteRepositories, MergeAuthor, SourceActionsWithoutChecks,
    SourceMergeAuthors,
};

use crate::secrets::SecretsDir;
use crate::{OrchestratorError, Result};

/// `fake_root`: where a `fake` forge keeps its bare repositories; only meaningful for local
/// experiments, so production configurations should not declare fake forges at all.
pub fn build_forges(
    config: &Config,
    secrets: &SecretsDir,
    fake_root: &Path,
) -> Result<BTreeMap<String, Box<dyn ForgeAdapter>>> {
    let mut forges: BTreeMap<String, Box<dyn ForgeAdapter>> = BTreeMap::new();
    for (name, forge) in &config.forges {
        let adapter: Box<dyn ForgeAdapter> = match forge.provider {
            ForgeProvider::Forgejo => {
                let token = secrets.get(&forge.credential_ref)?;
                Box::new(
                    ForgejoForge::new(&forge.api_base_url, &token, &forge.bot_login)
                        .with_source_actions(
                            source_action_repositories(config, name),
                            source_merge_authors(config, name),
                        )
                        .with_source_actions_without_checks(source_actions_without_checks(
                            config, name,
                        ))
                        .with_issue_writes(issue_write_repositories(config, name)),
                )
            }
            ForgeProvider::Fake => Box::new(
                FakeForge::new(&fake_root.join(name))
                    .with_issue_writes(issue_write_repositories(config, name)),
            ),
            ForgeProvider::Github => Box::new(github_binding(config, secrets, name)?),
        };
        forges.insert(name.clone(), adapter);
    }
    Ok(forges)
}

/// Remotes on forge `name` watched by a publish handler that may approve unchanged sources.
fn source_action_repositories(config: &Config, name: &str) -> BTreeSet<String> {
    source_action_handlers(config, name)
        .filter(|(_, handler)| handler.safe_verdict_action != SafeVerdictAction::Comment)
        .map(|(remote, _)| remote)
        .collect()
}

/// Authors per remote on forge `name` whose unchanged sources a merge handler may merge.
fn source_merge_authors(config: &Config, name: &str) -> SourceMergeAuthors {
    handler_authors(
        source_action_handlers(config, name)
            .filter(|(_, handler)| handler.safe_verdict_action == SafeVerdictAction::Merge),
    )
}

/// Authors per remote on forge `name` whose handlers opted into approving, or merging, an
/// unchanged source when the forge reports no checks at all.
fn source_actions_without_checks(config: &Config, name: &str) -> SourceActionsWithoutChecks {
    let opted_in = || {
        source_action_handlers(config, name)
            .filter(|(_, handler)| handler.safe_verdict_checks == SafeVerdictChecks::PassingOrNone)
    };
    SourceActionsWithoutChecks {
        approvals: handler_authors(
            opted_in().filter(|(_, h)| h.safe_verdict_action != SafeVerdictAction::Comment),
        ),
        merges: handler_authors(
            opted_in().filter(|(_, h)| h.safe_verdict_action == SafeVerdictAction::Merge),
        ),
    }
}

/// The authors each `(remote, handler)` pair names, as the adapter enforces them.
fn handler_authors<'a>(
    pairs: impl Iterator<Item = (String, &'a PullRequestHandler)>,
) -> SourceMergeAuthors {
    let mut authors = SourceMergeAuthors::default();
    for (remote, handler) in pairs {
        if handler.catch_all {
            authors.allow(&remote, MergeAuthor::Any);
        }
        for login in handler.authors.iter().flatten() {
            authors.allow(&remote, MergeAuthor::Login(login.clone()));
        }
        // Validation rejects an invalid pattern; one that fails here grants nothing.
        if let Some(pattern) = handler
            .author_regex
            .as_deref()
            .and_then(|p| author_pattern(p).ok())
        {
            authors.allow(&remote, MergeAuthor::Pattern(pattern));
        }
    }
    authors
}

/// Remotes on forge `name` where current configuration grants writing improvement issues.
fn issue_write_repositories(config: &Config, name: &str) -> IssueWriteRepositories {
    config
        .projects
        .values()
        .flat_map(|project| {
            project
                .improvement_issue_write_repositories()
                .into_iter()
                .filter_map(|id| project.repositories.get(id))
        })
        .filter(|repository| repository.forge == name)
        .map(|repository| repository.remote.clone())
        .collect()
}

/// Publish handlers paired with each watched remote on forge `name`.
fn source_action_handlers<'a>(
    config: &'a Config,
    name: &str,
) -> impl Iterator<Item = (String, &'a PullRequestHandler)> {
    let mut pairs = Vec::new();
    for project in config.projects.values() {
        let Some(discovery) = &project.pull_requests else {
            continue;
        };
        for id in &discovery.repositories {
            let Some(repository) = project.repositories.get(id).filter(|r| r.forge == name) else {
                continue;
            };
            for handler in &discovery.handlers {
                if handler.mode == PullRequestMode::Publish {
                    pairs.push((repository.remote.clone(), handler));
                }
            }
        }
    }
    pairs.into_iter()
}

fn github_binding(config: &Config, secrets: &SecretsDir, name: &str) -> Result<GithubForge> {
    let forge = config
        .forges
        .get(name)
        .filter(|f| f.provider == ForgeProvider::Github)
        .ok_or_else(|| {
            OrchestratorError::Invalid(format!("forge {name}: not a configured GitHub binding"))
        })?;
    let app = forge.github_app.as_ref().ok_or_else(|| {
        OrchestratorError::Invalid(format!("forge {name}: github_app is required"))
    })?;
    let mut repositories: BTreeSet<String> = config
        .projects
        .values()
        .flat_map(|p| p.repositories.values())
        .filter(|r| r.forge == name)
        .map(|r| r.remote.to_lowercase())
        .collect();
    let source_repositories = app_source_repositories(config, name, &repositories);
    repositories.extend(source_repositories.iter().cloned());
    let publication_repositories = config
        .projects
        .values()
        .filter(|p| {
            p.effects.publish_adaptation_merge_requests
                && (p.effects.allow_manual_github_publication
                    || p.pull_requests.as_ref().is_some_and(|d| {
                        d.handlers.iter().any(|h| {
                            h.mode == artidezi_config::model::PullRequestMode::Publish
                                && h.action == artidezi_config::model::PullRequestAction::Assess
                        })
                    }))
        })
        .flat_map(|p| p.repositories.values())
        .filter(|r| {
            r.forge == name
                && r.agent_access == artidezi_contract::common::RepositoryAccess::ReadWrite
        })
        .map(|r| r.remote.clone())
        .collect();
    Ok(GithubForge::new(
        GithubAppIdentity {
            client_id: app.client_id.clone(),
            installation_id: app.installation_id,
            account: app.account.clone(),
            bot_login: forge.bot_login.clone(),
        },
        &secrets.get(&forge.credential_ref)?,
        repositories,
    )?
    .with_source_repositories(source_repositories)?
    .with_publication_repositories(publication_repositories)?
    .with_source_actions(
        source_action_repositories(config, name),
        source_merge_authors(config, name),
    )?
    .with_source_actions_without_checks(source_actions_without_checks(config, name))?
    .with_adaptation_merges(adaptation_merge_repositories(config, name))?
    .with_issue_writes(issue_write_repositories(config, name))?)
}

/// Lowercased remotes on forge `name` that are app sources and no project's repository.
fn app_source_repositories(
    config: &Config,
    name: &str,
    project_repositories: &BTreeSet<String>,
) -> BTreeSet<String> {
    config
        .projects
        .values()
        .filter_map(|project| project.pull_requests.as_ref())
        .flat_map(|discovery| discovery.app_sources.values())
        .filter(|app| app.forge == name)
        .map(|app| app.remote.to_lowercase())
        .filter(|remote| !project_repositories.contains(remote))
        .collect()
}

/// Writable remotes on forge `name` in projects whose handlers may merge their own adaptations.
fn adaptation_merge_repositories(config: &Config, name: &str) -> BTreeSet<String> {
    config
        .projects
        .values()
        .filter(|p| {
            p.effects.merge_adaptation_merge_requests
                && p.pull_requests.as_ref().is_some_and(|d| {
                    d.handlers.iter().any(|h| {
                        h.mode == PullRequestMode::Publish
                            && h.adaptation_action == AdaptationAction::Merge
                    })
                })
        })
        .flat_map(|p| p.repositories.values())
        .filter(|r| {
            r.forge == name
                && r.agent_access == artidezi_contract::common::RepositoryAccess::ReadWrite
        })
        .map(|r| r.remote.clone())
        .collect()
}

/// Live authentication preflight, independent of SQLite, the scheduler and the worker.
pub fn verify_github_binding(
    config: &Config,
    secrets: &SecretsDir,
    name: &str,
) -> Result<Vec<String>> {
    Ok(github_binding(config, secrets, name)?.verify_installation()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_handlers(handlers: &str) -> Config {
        let yaml = include_str!("../../config/tests/fixtures/valid.yaml").replace(
            "      merge_source_merge_request_on_safe_verdict: false",
            "      merge_source_merge_request_on_safe_verdict: true",
        );
        parse_with_handlers(&yaml, handlers, "")
    }

    /// The fixture project, without the merge effect, with these handlers followed by more
    /// project settings.
    fn with_handlers_and(handlers: &str, more: &str) -> Config {
        let yaml = include_str!("../../config/tests/fixtures/valid.yaml");
        parse_with_handlers(yaml, handlers, more)
    }

    fn parse_with_handlers(yaml: &str, handlers: &str, more: &str) -> Config {
        let config = artidezi_config::parse(&format!(
            "{yaml}    pull_requests:\n      poll_interval_seconds: 60\n      settle_seconds: 0\n      max_runs_per_pull_request: 1\n      max_active_tasks: 1\n      repositories: [ansible-role-notes]\n      handlers:\n{handlers}{more}"
        ))
        .unwrap();
        assert!(
            artidezi_config::validate(&config).is_empty(),
            "{:?}",
            artidezi_config::validate(&config)
        );
        config
    }

    fn handler(id: &str, selector: &str, action: &str) -> String {
        format!(
            "        - id: {id}\n          {selector}\n          mode: publish\n          safe_verdict_action: {action}\n          action: assess\n          require_successful_checks: true\n          instructions: Assess.\n"
        )
    }

    #[test]
    fn merge_scope_follows_each_merge_handlers_author_selector() {
        let remote = "acme/ansible-role-notes";
        let config = with_handlers(&format!(
            "{}{}",
            handler("bots", r#"author_regex: '[a-z-]+\[bot\]'"#, "merge"),
            handler("people", "authors: [maintainer]", "approve"),
        ));
        let authors = source_merge_authors(&config, "forge-acme");
        assert!(authors.permits(remote, "Renovate[bot]"));
        assert!(!authors.permits(remote, "renovate[bot]-x"));
        // An approve handler grants no merge.
        assert!(!authors.permits(remote, "maintainer"));
        assert!(source_action_repositories(&config, "forge-acme").contains(remote));

        let config = with_handlers(&handler("everyone", "catch_all: true", "merge"));
        let authors = source_merge_authors(&config, "forge-acme");
        assert!(authors.permits(remote, "anyone"));
        assert!(!authors.permits("acme/acme-playbook", "anyone"));
        // Without the opt-in, nothing may act on a head without checks.
        let without = source_actions_without_checks(&config, "forge-acme");
        assert!(!without.approvals.permits(remote, "anyone"));
        assert!(!without.merges.permits(remote, "anyone"));
    }

    #[test]
    fn acting_without_checks_follows_only_opted_in_handlers() {
        let remote = "acme/ansible-role-notes";
        let opted_in = |id: &str, selector: &str, action: &str| {
            handler(id, selector, action).replace(
                "require_successful_checks: true",
                "require_successful_checks: false\n          safe_verdict_checks: passing_or_none",
            )
        };
        let config = with_handlers(&format!(
            "{}{}{}",
            opted_in("bots", "authors: [renovate-bot]", "merge"),
            opted_in("people", "authors: [maintainer]", "approve"),
            handler("others", "authors: [other-bot]", "merge"),
        ));
        let without = source_actions_without_checks(&config, "forge-acme");
        assert!(without.approvals.permits(remote, "renovate-bot"));
        assert!(without.merges.permits(remote, "renovate-bot"));
        // An approve handler's opt-in grants no merge.
        assert!(without.approvals.permits(remote, "maintainer"));
        assert!(!without.merges.permits(remote, "maintainer"));
        // A handler that did not opt in still needs passing checks.
        assert!(!without.approvals.permits(remote, "other-bot"));
        assert!(!without.merges.permits(remote, "other-bot"));
        assert!(source_merge_authors(&config, "forge-acme").permits(remote, "other-bot"));
    }

    #[test]
    fn app_sources_are_source_only_unless_a_project_has_the_repository() {
        let config = with_handlers_and(
            &handler("bots", "authors: [renovate-bot]", "comment"),
            "      app_sources:\n        shop: {title_regex: shop, forge: forge-acme, remote: Acme/Shop, branch: main}\n",
        );
        let of = |name: &str, project: &[&str]| {
            app_source_repositories(
                &config,
                name,
                &project.iter().map(|r| r.to_string()).collect(),
            )
        };
        assert_eq!(of("forge-acme", &[]), ["acme/shop".to_owned()].into());
        assert!(of("forge-acme", &["acme/shop"]).is_empty());
        assert!(of("other", &[]).is_empty());
    }

    #[test]
    fn issue_writes_follow_improvements_and_a_publishing_assessment() {
        let improvements = "    improvements:\n      level: important\n      max_open_fix_prs: 2\n      report_repositories: [acme-playbook]\n";
        let with = |handlers: &str, improvements: &str| {
            issue_write_repositories(&with_handlers_and(handlers, improvements), "forge-acme")
        };
        let publishing = handler("bots", "authors: [renovate-bot]", "comment");
        let granted = with(&publishing, improvements);
        assert!(granted.permits("acme/ansible-role-notes"));
        // A read-only repository receives issues only as a report repository.
        assert!(granted.permits("acme/acme-playbook"));
        let granted = with(
            &publishing,
            &improvements.replace("      report_repositories: [acme-playbook]\n", ""),
        );
        assert!(granted.permits("acme/ansible-role-notes"));
        assert!(!granted.permits("acme/acme-playbook"));
        // Dry runs record proposed issues only, and without the block there is nothing to report.
        let dry_run = publishing
            .replace("mode: publish", "mode: dry_run")
            .replace("          safe_verdict_action: comment\n", "");
        assert_eq!(with(&dry_run, improvements).remotes().count(), 0);
        assert_eq!(with(&publishing, "").remotes().count(), 0);
        assert_eq!(
            issue_write_repositories(&with_handlers_and(&publishing, improvements), "other")
                .remotes()
                .count(),
            0
        );
    }
}
