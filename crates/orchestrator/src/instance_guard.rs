// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! The instance guard of improvement rows and fix tasks.
//!
//! An improvement row's issue number and ArtiDezi's ownership of the issue, an assessment's
//! delivery and a fix task's PR mean something only on the forge instance (provider, API base URL
//! and bot login) they were resolved against: a row's and a delivery's on the one the assessment
//! froze, a fix task's on the one its own policy froze. While the forge is configured with another
//! instance, ArtiDezi neither reads nor writes anything there for them, and leaves them as they are.
//!
//! [`instance_changed`] is the one check. Every step for a row, an assessment's delivery or a fix
//! task asks it at its entry, through [`row_instance_changed`], [`delivery_instance_changed`] or
//! [`fix_instance_changed`], and skips the row or task when it fails. The forge handles of these
//! steps come only from the guard as well: the reporter's from
//! [`Pass::frozen_forge`](crate::improvement_issues::Pass::frozen_forge) and
//! [`Pass::row_forge`](crate::improvement_issues::Pass::row_forge), fix tasks' from
//! [`Orchestrator::fix_forge`], so that a step which skipped its entry's check still cannot reach
//! another instance.

use artidezi_config::ResolvedProjectPolicy;
use artidezi_contract::common::RepositoryAccess;
use artidezi_forge::ForgeAdapter;
use artidezi_store::model::{ImprovementIssue, Task};

use crate::improvements::ForgeInstance;
use crate::{Orchestrator, OrchestratorError, Result};

fn invalid(message: impl Into<String>) -> OrchestratorError {
    OrchestratorError::Invalid(message.into())
}

/// A forge handle granted by the guard, or why the forge is now another instance.
pub(crate) enum Guarded<T> {
    Same(T),
    Other(String),
}

impl<T> Guarded<T> {
    /// The handle, or an error for a step reached without its entry's check: it never reaches
    /// another instance either way.
    pub(crate) fn required(self) -> Result<T> {
        match self {
            Guarded::Same(handle) => Ok(handle),
            Guarded::Other(reason) => Err(invalid(format!("left as it is: {reason}"))),
        }
    }
}

/// Why the forge configured now is not the instance `frozen` froze for a repository on `forge`,
/// if it is not. A repository missing from the policy, or frozen on another forge, never counts
/// as the same instance.
pub(crate) fn instance_changed(
    config: &artidezi_config::Config,
    frozen: &ResolvedProjectPolicy,
    repository_id: &str,
    forge: &str,
) -> Option<String> {
    let changed = || Some(format!("{forge} is now another forge instance"));
    let instance = frozen
        .repositories
        .get(repository_id)
        .filter(|repository| repository.forge == forge)
        .and_then(|repository| ForgeInstance::frozen(repository, config));
    let (Some(instance), Some(configured)) = (instance, config.forges.get(forge)) else {
        return changed();
    };
    ForgeInstance::configured(configured)
        .mismatch(&instance)
        .and_then(|_| changed())
}

/// The policy of a task as it was frozen.
pub(crate) fn frozen_policy(task: &Task) -> Result<ResolvedProjectPolicy> {
    serde_json::from_str(&task.policy_snapshot).map_err(|e| invalid(e.to_string()))
}

/// Why a row's forge is no longer the instance its assessment froze, if it is not: the row's issue
/// number then names another issue there, or none.
pub(crate) fn row_instance_changed(
    db: &artidezi_store::Db,
    config: &artidezi_config::Config,
    row: &ImprovementIssue,
) -> Result<Option<String>> {
    let assessed = frozen_policy(&db.get_task(&row.task_id)?)?;
    Ok(instance_changed(
        config,
        &assessed,
        &row.repository_id,
        &row.forge,
    ))
}

/// Why a forge of an assessment's source, or of a repository it may publish to, is no longer the
/// instance the assessment froze, if one is not: the reads of its delivery would find another
/// change there, or none.
pub(crate) fn delivery_instance_changed(
    config: &artidezi_config::Config,
    assessed: &ResolvedProjectPolicy,
) -> Option<String> {
    let source = assessed
        .source_pull_request
        .as_ref()
        .map(|source| source.repository_id.as_str());
    assessed
        .repositories
        .iter()
        .filter(|(id, repository)| {
            Some(id.as_str()) == source || repository.access == RepositoryAccess::ReadWrite
        })
        .find_map(|(id, repository)| instance_changed(config, assessed, id, &repository.forge))
}

/// Why the forge of a fix task's repository is no longer the instance its policy froze, if it is
/// not: its PR's number then names another pull request there, or none. Its policy froze the
/// instance its row's assessment froze, since admission admits a row only on that one.
pub(crate) fn fix_instance_changed(
    config: &artidezi_config::Config,
    task: &Task,
) -> Result<Option<String>> {
    let fix = crate::fix_tasks::fix_of(task)?.ok_or_else(|| invalid("not a fix task"))?;
    let policy = frozen_policy(task)?;
    let forge = policy
        .repositories
        .get(&fix.repository_id)
        .ok_or_else(|| invalid("the fix's repository is not in its policy"))?
        .forge
        .clone();
    Ok(instance_changed(
        config,
        &policy,
        &fix.repository_id,
        &forge,
    ))
}

/// [`fix_instance_changed`] for any task: `None` for tasks other than fixes. Local recovery, which
/// has no forge, asks it too before it moves a task on.
pub(crate) fn task_instance_changed(
    config: &artidezi_config::Config,
    task: &Task,
) -> Result<Option<String>> {
    if crate::fix_tasks::fix_of(task)?.is_none() {
        return Ok(None);
    }
    fix_instance_changed(config, task)
}

/// Why the forge of any repository of a fix task's policy, read-only context included, is no
/// longer the instance the policy froze, if one is not: a revision would read its inputs there.
pub(crate) fn fix_inputs_instance_changed(
    config: &artidezi_config::Config,
    task: &Task,
) -> Result<Option<String>> {
    if let Some(reason) = fix_instance_changed(config, task)? {
        return Ok(Some(reason));
    }
    let policy = frozen_policy(task)?;
    Ok(policy
        .repositories
        .iter()
        .find_map(|(id, repository)| instance_changed(config, &policy, id, &repository.forge)))
}

impl Orchestrator {
    /// [`row_instance_changed`] with the current configuration.
    pub(crate) fn row_instance_changed(&self, row: &ImprovementIssue) -> Result<Option<String>> {
        row_instance_changed(&self.db, &self.config, row)
    }

    /// [`fix_instance_changed`] with the current configuration; `None` for other tasks.
    pub(crate) fn fix_instance_changed(&self, task: &Task) -> Result<Option<String>> {
        task_instance_changed(&self.config, task)
    }

    /// The forge of a repository of a fix task, only while it is the instance the task's policy
    /// froze: the only way fix tasks' own steps reach a forge.
    pub(crate) fn fix_forge(
        &self,
        task: &Task,
        repository_id: &str,
    ) -> Result<Guarded<&dyn ForgeAdapter>> {
        let policy = frozen_policy(task)?;
        let forge = &policy
            .repositories
            .get(repository_id)
            .ok_or_else(|| invalid(format!("{repository_id} is not in the fix's policy")))?
            .forge;
        if let Some(reason) = instance_changed(&self.config, &policy, repository_id, forge) {
            return Ok(Guarded::Other(reason));
        }
        Ok(Guarded::Same(self.forge(forge)?))
    }
}

#[cfg(test)]
mod tests {
    /// The reporter's own forge access is private to its module, so only the guard's handles
    /// reach it from elsewhere. Fix tasks' steps share the orchestrator's forges with every other
    /// task, so their module is held to [`super::Orchestrator::fix_forge`] here.
    #[test]
    fn fix_task_and_row_steps_reach_forges_only_through_the_guard() {
        for (module, source) in [
            ("fix_tasks.rs", include_str!("fix_tasks.rs")),
            ("improvement_fixes.rs", include_str!("improvement_fixes.rs")),
        ] {
            for unguarded in [
                ".forge(",
                "forge_adapter(",
                "self.forges",
                "listing_client(",
                "resolve_bases(",
            ] {
                assert!(
                    !source.contains(unguarded),
                    "{module} uses `{unguarded}`; get the forge from the instance guard"
                );
            }
        }
    }
}
