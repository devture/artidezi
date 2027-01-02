// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
// SPDX-License-Identifier: Apache-2.0

//! Opt-in publication, approval and merge of source assessments. No automatic releases.
//! Plans precede remote effects in the durable event log; explicit retries reconcile receipts.

use crate::{Orchestrator, OrchestratorError, Result, discovery::source_of};
use artidezi_config::model::{
    AdaptationAction, DeliveryMode, PullRequestAction, PullRequestMode, SafeVerdictAction,
    SafeVerdictChecks,
};
use artidezi_config::model::{canonical_api_base_url, same_api_base_url};
use artidezi_config::{ResolvedProjectPolicy, ResolvedRepository};
use artidezi_contract::time::Timestamp;
use artidezi_contract::{
    Job,
    attempt::{AttemptRecord, RepositoryCollection},
    common::{CommitSha, Outcome, RepositoryAccess},
    result::AgentResult,
};
use artidezi_forge::{MergeRequestState as RemoteState, NewMergeRequest};
use artidezi_store::model::*;
use git2::Oid;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fmt::Write as _};

pub(crate) const PROPOSAL_CHANGED: &str = "Published proposal changed; maintainer review required";

#[derive(Serialize, Deserialize)]
struct ProposalPlan {
    repository: String,
    branch: String,
    head: CommitSha,
    cache_ref: String,
    title: String,
    body: String,
}

/// Marks a planned source action that proceeded with no forge checks reported for its head.
fn checks_receipt(mut payload: serde_json::Value, without_checks: bool) -> serde_json::Value {
    if without_checks {
        payload["forge_checks"] = "none".into();
    }
    payload
}

fn invalid(message: &str) -> OrchestratorError {
    OrchestratorError::Invalid(message.into())
}
fn outdated(message: &str) -> OrchestratorError {
    OrchestratorError::Outdated(message.into())
}
pub(crate) fn digest(text: &str) -> String {
    hex::encode(Sha256::digest(text))
}
pub(crate) fn limited(text: &str, limit: usize) -> String {
    let mut value: String = text.trim().chars().take(limit).collect();
    if text.trim().chars().count() > limit {
        value.push('…');
    }
    // Agent prose must not send unsolicited mentions to repository participants.
    neutralize_markers(&value.replace('@', "@\u{200b}"))
}

/// Breaks every HTML comment in `text` that starts like one of ArtiDezi's markers
/// (`<!-- artidezi:…`), so untrusted text can never carry a marker that recovery would read as
/// the controller's. A zero-width space after `<!` keeps the text visible as it was.
pub(crate) fn neutralize_markers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("<!--") {
        let (before, comment) = rest.split_at(index);
        out.push_str(before);
        let content = comment[4..].trim_start();
        let reserved = content
            .get(..8)
            .is_some_and(|word| word.eq_ignore_ascii_case("artidezi"));
        out.push_str(if reserved { "<!\u{200b}--" } else { "<!--" });
        rest = &comment[4..];
    }
    out.push_str(rest);
    out
}
/// Names an adaptation after the source pull request it replaces. The series usually starts with
/// the source's own commit, so its subject alone would repeat the source title in PR lists.
/// `source_remote` is set when the adaptation is published in another repository than the source.
/// The result fits Forgejo's 255-byte title limit after mention sanitizing, so the forge stores it
/// unchanged and the receipt check can compare it exactly.
fn adaptation_title(number: u64, source_remote: Option<&str>, subject: Option<&str>) -> String {
    const MAX_BYTES: usize = 250;
    let reference = format!("{}#{number}", source_remote.unwrap_or_default());
    let title = match subject.map(str::trim).filter(|s| !s.is_empty()) {
        Some(subject) => format!("Adapt {reference}: {subject}"),
        None => format!("Adapt {reference}"),
    };
    // Agent-authored subjects must not send unsolicited mentions to repository participants.
    let title = title.replace('@', "@\u{200b}");
    if title.len() <= MAX_BYTES {
        return title;
    }
    let mut end = MAX_BYTES - '…'.len_utf8();
    while !title.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &title[..end])
}

pub(crate) fn summary(result: &AgentResult) -> String {
    let mut body = limited(&result.summary, 3000);
    if let Some(risk) = &result.risk_hint {
        body.push_str(&format!(
            "\n\n**Agent-assessed risk: {:?}.** {}",
            risk.level,
            limited(&risk.rationale, 600)
        ));
    }
    if !result.questions_for_human.is_empty() {
        let heading = if result.questions_for_human.len() == 1 {
            "Maintainer question"
        } else {
            "Maintainer questions"
        };
        body.push_str(&format!("\n\n### {heading}\n"));
        for question in &result.questions_for_human {
            body.push_str(&format!("\n- {}", limited(question, 600)));
        }
    }
    body
}

fn evidence_kind(kind: artidezi_contract::result::EvidenceKind) -> &'static str {
    match kind {
        artidezi_contract::result::EvidenceKind::ReleaseNotes => "Release notes",
        artidezi_contract::result::EvidenceKind::Changelog => "Changelog",
        artidezi_contract::result::EvidenceKind::UpstreamDiff => "Upstream diff",
        artidezi_contract::result::EvidenceKind::Documentation => "Documentation",
        artidezi_contract::result::EvidenceKind::LocalCheck => "Local check",
        artidezi_contract::result::EvidenceKind::Other => "Evidence",
    }
}

pub(crate) fn plain_note(value: &str) -> String {
    let sanitized = restrict_links(&escape_html(&unwrap_angle_destinations(&limited(
        &value.replace(['\n', '\r'], " "),
        600,
    ))));
    checked_links(sanitized, |text| inline_code(text, usize::MAX))
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Where a link destination starts after `]` at `rest[0]`: after `](` for inline links and
/// images, after `]:` for reference definitions, past the whitespace Markdown allows there (ASCII
/// only: other Unicode whitespace belongs to the destination).
fn destination_start(rest: &str) -> usize {
    match rest[1..].strip_prefix('(') {
        Some(inline) => rest.len() - inline.trim_start_matches([' ', '\t', '\n', '\r']).len(),
        // A definition's destination follows on the same line, or it is not checked.
        None => rest.len() - rest[2..].trim_start_matches([' ', '\t']).len(),
    }
}

/// Rewrites angle-delimited link destinations (`](<…>)`, `]: <…>`) as plain ones before raw
/// HTML is escaped. Escaping turns their brackets into `&lt;`/`&gt;`, which Markdown no longer
/// reads as delimiters but as part of a relative destination, so the allowlist must see the
/// destination itself. One that a plain destination cannot express (with whitespace or brackets)
/// stays delimited, is escaped, and then fails the allowlist.
fn unwrap_angle_destinations(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("](").into_iter().chain(rest.find("]:")).min() {
        let start = index + destination_start(&rest[index..]);
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        if let Some(delimited) = rest.strip_prefix('<')
            && let Some(end) = delimited.find('>')
            && !delimited[..end].is_empty()
            && !delimited[..end].contains(|c: char| c.is_whitespace() || c == '<')
        {
            out.push_str(&delimited[..end]);
            rest = &delimited[end + 1..];
        }
    }
    out.push_str(rest);
    out
}

/// Breaks every link destination in HTML-escaped Markdown that is not HTTP(S): inline links and
/// images (`](…)`) and reference definitions (`[label]: …`, at any indentation and also with
/// the destination on the next line), which reference links (`[text][label]`, `[label]`) use.
/// Autolinks and raw HTML cannot form, since `<` is already escaped. A zero-width space between
/// `]` and `(` or `:` keeps the text but breaks the syntax.
fn restrict_links(escaped: &str) -> String {
    let mut out = String::with_capacity(escaped.len());
    let mut rest = escaped;
    while let Some(index) = rest.find("](").into_iter().chain(rest.find("]:")).min() {
        let (before, after) = rest.split_at(index + 1);
        out.push_str(before);
        // An escaped `&lt;` is not a delimiter but part of a relative destination: angle-delimited
        // destinations were unwrapped before escaping, and any left over fail here.
        let target = &rest[index + destination_start(&rest[index..])..];
        let target = target.get(..8).unwrap_or(target).to_ascii_lowercase();
        if !(target.starts_with("https://") || target.starts_with("http://")) {
            out.push('\u{200b}');
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Whether a CommonMark parser reads any link, image or reference definition (used or not) in
/// `markdown` with a destination other than HTTP(S).
fn links_elsewhere(markdown: &str) -> bool {
    use pulldown_cmark::{Event, Options, Parser, Tag};
    let http = |destination: &str| {
        let scheme = destination
            .get(..8)
            .unwrap_or(destination)
            .to_ascii_lowercase();
        scheme.starts_with("https://") || scheme.starts_with("http://")
    };
    // The extensions forges commonly render, which change what counts as a link.
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS;
    let mut parser = Parser::new_ext(markdown, options);
    let mut elsewhere = false;
    for event in parser.by_ref() {
        if let Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) = event {
            elsewhere |= !http(&dest_url);
        }
    }
    elsewhere
        || parser
            .reference_definitions()
            .iter()
            .any(|(_, definition)| !http(&definition.dest))
}

/// The string-level sanitizing is the first layer; this is the second. It parses the sanitized
/// text as Markdown and, when the parser finds a destination other than HTTP(S) that the string
/// checks missed, breaks every link in it: its brackets become character references, which
/// render the same but form no link syntax. Should a link still form, the text is shown as code
/// (`literal`), which forms none.
fn checked_links(sanitized: String, literal: impl Fn(&str) -> String) -> String {
    if !links_elsewhere(&sanitized) {
        return sanitized;
    }
    let broken = sanitized.replace('[', "&#91;").replace(']', "&#93;");
    if !links_elsewhere(&broken) {
        return broken;
    }
    literal(&sanitized)
}

/// A fenced code block of `text`, with a fence longer than any backtick run in it.
fn code_block(text: &str) -> String {
    let longest = text
        .split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}text\n{text}\n{fence}")
}

/// Agent-written Markdown for a forge page: mentions neutralized, raw HTML escaped and links
/// limited to HTTP(S), as a Markdown parser reads the result.
pub(crate) fn markdown_prose(value: &str, limit: usize) -> String {
    let sanitized = restrict_links(&escape_html(&unwrap_angle_destinations(&limited(
        value, limit,
    ))));
    checked_links(sanitized, code_block)
}

pub(crate) fn markdown_label(value: &str, limit: usize) -> String {
    limited(value, limit)
        .replace('\\', "\\\\")
        .replace('`', "\\`")
        .replace('*', "\\*")
        .replace('_', "\\_")
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub(crate) fn inline_code(value: &str, limit: usize) -> String {
    let value = limited(value, limit).replace(['\n', '\r'], " ");
    let longest = value
        .split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    format!("{fence} {value} {fence}")
}

fn safe_url(value: &str) -> String {
    neutralize_markers(value)
        .trim()
        .chars()
        .map(|character| match character {
            '(' => "%28".to_owned(),
            ')' => "%29".to_owned(),
            '\n' | '\r' => " ".to_owned(),
            _ => character.to_string(),
        })
        .collect()
}

fn evidence_source(source: &str, repository: &ResolvedRepository) -> String {
    let source = neutralize_markers(source.trim());
    let source = source.as_str();
    if !(source.starts_with("https://") || source.starts_with("http://")) {
        return inline_code(source, 500);
    }

    let Some((prefix, path)) = source
        .split_once("//")
        .and_then(|(_, rest)| rest.split_once('/'))
    else {
        return inline_code(source, 500);
    };
    let segments: Vec<_> = path.split('/').filter(|part| !part.is_empty()).collect();
    let commit_index = segments.iter().position(|part| *part == "commit");
    let is_same_repository = segments
        .windows(2)
        .any(|window| format!("{}/{}", window[0], window[1]) == repository.remote);
    let Some(commit_index) = commit_index.filter(|index| segments.get(index + 1).is_some()) else {
        return format!("[source]({})", safe_url(source));
    };
    let commit = segments[commit_index + 1];
    let commit_label: String = commit.chars().take(12).collect();
    if is_same_repository {
        let repo_url = format!("https://{prefix}/{}", repository.remote);
        return format!(
            "[{}]({repo_url}) @ [{}]({})",
            markdown_label(&repository.remote, 300),
            markdown_label(&commit_label, 32),
            safe_url(source)
        );
    }
    let Some(repo_name) = segments.get(0..2).map(|parts| parts.join("/")) else {
        return format!("[source]({})", safe_url(source));
    };
    let repo_url = format!("https://{prefix}/{repo_name}");
    format!(
        "[{}]({repo_url}) @ [{}]({})",
        markdown_label(&repo_name, 300),
        markdown_label(&commit_label, 32),
        safe_url(source)
    )
}

fn evidence_section(result: &AgentResult, repository: &ResolvedRepository) -> String {
    evidence_details(&result.evidence, repository)
}

/// Evidence in a collapsed block, with HTTP(S) sources as links and everything else as code.
pub(crate) fn evidence_details(
    evidence: &[artidezi_contract::result::Evidence],
    repository: &ResolvedRepository,
) -> String {
    if evidence.is_empty() {
        return String::new();
    }
    let count = evidence.len();
    let noun = if count == 1 { "item" } else { "items" };
    let mut body = format!("<details>\n<summary>Evidence ({count} {noun})</summary>\n\n");
    for evidence in evidence {
        let source = evidence_source(&evidence.source, repository);
        let note = plain_note(&evidence.note);
        if note.is_empty() {
            writeln!(body, "- **{}:** {}", evidence_kind(evidence.kind), source).unwrap();
        } else {
            writeln!(
                body,
                "- **{}:** {} — {}",
                evidence_kind(evidence.kind),
                source,
                note
            )
            .unwrap();
        }
    }
    body.push_str("\n</details>\n");
    body
}

impl Orchestrator {
    /// What the source's review says about an assessment.
    pub(crate) fn assessment_body(
        &self,
        task: &Task,
        result: &AgentResult,
        policy: &ResolvedProjectPolicy,
        automatic: bool,
        without_checks: bool,
    ) -> Result<String> {
        let source = policy
            .source_pull_request
            .as_ref()
            .ok_or_else(|| invalid("missing source identity"))?;
        let repo = &policy.repositories[&source.repository_id];
        let marker = format!("<!-- artidezi:assessment:{} -->", task.id);
        let verdict = match result.outcome {
            Outcome::ApproveUntouched if automatic => {
                "Approved: no adaptation is required under the configured project policy."
            }
            Outcome::ApproveUntouched => {
                "Assessment only: no adaptation is required; no approval or merge was requested."
            }
            Outcome::Proposal if source.adaptation_action == AdaptationAction::Merge => {
                "The agent prepared adaptations. ArtiDezi merges them once their checks pass, unless a reviewer requests changes."
            }
            Outcome::Proposal => {
                "The agent prepared adaptations for human review. The original change remains open."
            }
            Outcome::NeedsHuman => "The assessment needs a maintainer decision.",
            Outcome::RetryLater | Outcome::Failed => unreachable!(),
        };
        let mut body = format!("{verdict}\n\n{}", summary(result));
        if without_checks {
            body.push_str(
                "\n\n**No forge checks were reported for this commit.** This handler accepts that, so the approval rests on ArtiDezi's assessment alone.",
            );
        }
        body.push_str("\n\n");
        body.push_str(&evidence_section(result, repo));
        for mr in self.db.list_merge_requests(&task.id)? {
            body.push_str(&format!("\n\nAdaptation: {}", mr.url));
        }
        body.push_str(&format!(
            "\n\nAssessed source `{}`.\n\n{marker}",
            source.input.commit
        ));
        Ok(body)
    }

    pub(crate) fn protected_repositories(
        &self,
        policy: &ResolvedProjectPolicy,
        record: &AttemptRecord,
        result: &AgentResult,
    ) -> Result<BTreeSet<String>> {
        let mut repositories = BTreeSet::new();
        for collection in &record.repositories {
            if !result
                .repositories
                .iter()
                .any(|r| r.id == collection.id && r.changed)
            {
                continue;
            }
            let resolved = &policy.repositories[collection.id.as_str()];
            if self.collection_changes_protected_paths(resolved, collection)? {
                repositories.insert(collection.id.to_string());
            }
        }
        Ok(repositories)
    }

    fn collection_changes_protected_paths(
        &self,
        resolved: &ResolvedRepository,
        collection: &RepositoryCollection,
    ) -> Result<bool> {
        let series = collection
            .series
            .as_ref()
            .ok_or_else(|| invalid("missing series"))?;
        let protected = self.forge(&resolved.forge)?.protected_paths();
        let cache = self.cache(&resolved.forge, &resolved.remote)?;
        let base = cache
            .repo()
            .find_commit(Oid::from_str(collection.base_commit.as_str())?)?;
        for commit in &series.commits {
            let head = cache
                .repo()
                .find_commit(Oid::from_str(commit.sha.as_str())?)?;
            let diff =
                cache
                    .repo()
                    .diff_tree_to_tree(Some(&base.tree()?), Some(&head.tree()?), None)?;
            if diff.deltas().any(|delta| {
                [delta.old_file().path(), delta.new_file().path()]
                    .iter()
                    .flatten()
                    .any(|path| protected.iter().any(|prefix| path.starts_with(prefix)))
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn workflow_publication_authorized(
        &self,
        task: &Task,
        attempt: &Attempt,
    ) -> Result<bool> {
        let record = attempt
            .attempt_record
            .as_ref()
            .ok_or_else(|| invalid("missing attempt record"))?;
        Ok(self.db.list_events(&task.id)?.iter().any(|event| {
            matches!(
                event.kind.as_str(),
                "publication.workflow_authorized" | "publication.workflow_auto_authorized"
            ) && event.attempt_id.as_deref() == Some(&attempt.id)
                && event.payload["attempt_record_sha256"] == record.sha256
        }))
    }

    /// Whether the attempt may publish its changes to the `protected` repositories' workflow
    /// directories: a person authorized it, or every change there only moves an action or image
    /// reference to another version. The latter is recorded as an automatic authorization bound to
    /// the attempt record; otherwise the changed files are recorded for a person to review.
    pub(crate) fn workflow_publication_permitted(
        &self,
        task: &Task,
        attempt: &Attempt,
        policy: &ResolvedProjectPolicy,
        record: &AttemptRecord,
        protected: &BTreeSet<String>,
    ) -> Result<bool> {
        if protected.is_empty() || self.workflow_publication_authorized(task, attempt)? {
            return Ok(true);
        }
        let digest = &attempt
            .attempt_record
            .as_ref()
            .ok_or_else(|| invalid("missing attempt record"))?
            .sha256;
        let mut files = Vec::new();
        let mut changes = Vec::new();
        let mut version_only = true;
        for collection in &record.repositories {
            if !protected.contains(collection.id.as_str()) {
                continue;
            }
            let resolved = &policy.repositories[collection.id.as_str()];
            let (paths, references) = self.workflow_file_changes(resolved, collection)?;
            for path in paths {
                files.push(serde_json::json!({"repository": collection.id, "path": path}));
            }
            match references {
                Some(references) => {
                    for (path, change) in references {
                        changes.push(serde_json::json!({
                            "repository": collection.id,
                            "path": path,
                            "location": change.location,
                            "from": change.from,
                            "to": change.to,
                        }));
                    }
                }
                None => version_only = false,
            }
        }
        if version_only {
            self.db.record_event(
                Some(&task.id),
                Some(&attempt.id),
                "orchestrator",
                "publication.workflow_auto_authorized",
                serde_json::json!({
                    "attempt_record_sha256": digest,
                    "repositories": protected,
                    "files": files,
                    "changes": changes,
                }),
            )?;
            return Ok(true);
        }
        let recorded = self.db.list_events(&task.id)?.iter().any(|event| {
            event.kind == "publication.workflow_review_required"
                && event.attempt_id.as_deref() == Some(&attempt.id)
                && event.payload["attempt_record_sha256"] == *digest
        });
        if !recorded {
            self.db.record_event(
                Some(&task.id),
                Some(&attempt.id),
                "orchestrator",
                "publication.workflow_review_required",
                serde_json::json!({
                    "attempt_record_sha256": digest,
                    "repositories": protected,
                    "files": files,
                }),
            )?;
        }
        Ok(false)
    }

    /// The workflow files a collection's series changes, and the reference changes in its last
    /// commit if every commit only moves workflow references to other versions.
    #[allow(clippy::type_complexity)]
    fn workflow_file_changes(
        &self,
        resolved: &ResolvedRepository,
        collection: &RepositoryCollection,
    ) -> Result<(
        BTreeSet<String>,
        Option<Vec<(String, crate::workflow_versions::ReferenceChange)>>,
    )> {
        let series = collection
            .series
            .as_ref()
            .ok_or_else(|| invalid("missing series"))?;
        let protected = self.forge(&resolved.forge)?.protected_paths();
        let cache = self.cache(&resolved.forge, &resolved.remote)?;
        let repo = cache.repo();
        let base = repo.find_commit(Oid::from_str(collection.base_commit.as_str())?)?;
        let mut files = BTreeSet::new();
        let mut changes = Some(Vec::new());
        for commit in &series.commits {
            let head = repo.find_commit(Oid::from_str(commit.sha.as_str())?)?;
            let diff = repo.diff_tree_to_tree(Some(&base.tree()?), Some(&head.tree()?), None)?;
            let mut references = Some(Vec::new());
            for delta in diff.deltas() {
                let old = delta.old_file();
                let new = delta.new_file();
                let paths = [old.path(), new.path()];
                let touched: Vec<&std::path::Path> = paths
                    .iter()
                    .flatten()
                    .copied()
                    .filter(|path| protected.iter().any(|prefix| path.starts_with(prefix)))
                    .collect();
                if touched.is_empty() {
                    continue;
                }
                for path in &touched {
                    files.insert(path.to_string_lossy().into_owned());
                }
                // Only an edited file keeps its name, mode and kind.
                let file = (delta.status() == git2::Delta::Modified
                    && old.path() == new.path()
                    && old.mode() == new.mode()
                    && matches!(
                        new.mode(),
                        git2::FileMode::Blob | git2::FileMode::BlobExecutable
                    ))
                .then(|| new.path())
                .flatten();
                let classified = match file {
                    Some(path) => {
                        let old = repo.find_blob(old.id())?;
                        let new = repo.find_blob(new.id())?;
                        crate::workflow_versions::version_only_changes(old.content(), new.content())
                            .map(|found| (path.to_string_lossy().into_owned(), found))
                    }
                    None => None,
                };
                match (classified, references.as_mut()) {
                    (Some((path, found)), Some(references)) => {
                        references.extend(found.into_iter().map(|change| (path.clone(), change)));
                    }
                    _ => references = None,
                }
            }
            changes = references.filter(|_| changes.is_some());
        }
        Ok((files, changes))
    }

    pub(crate) fn require_source_authority(
        &self,
        task: &Task,
        policy: &ResolvedProjectPolicy,
    ) -> Result<()> {
        self.check_source_authority(task, policy, true)
    }

    /// Whether the task and the current configuration still grant the source's authority. Reads
    /// only stored state and configuration, also while a forge backs off.
    pub(crate) fn source_authority_stands(
        &self,
        task: &Task,
        policy: &ResolvedProjectPolicy,
    ) -> bool {
        self.check_source_authority(task, policy, false).is_ok()
    }

    /// Checks the source's authority without calling the forge. With `backoff`, a forge that is
    /// backing off fails the check with its temporary error.
    fn check_source_authority(
        &self,
        task: &Task,
        policy: &ResolvedProjectPolicy,
        backoff: bool,
    ) -> Result<()> {
        let source = policy
            .source_pull_request
            .as_ref()
            .ok_or_else(|| invalid("missing source identity"))?;
        if task.kind != TaskKind::PullRequest
            || task.delivery_mode != DeliveryMode::MergeRequest
            || policy.delivery_mode != task.delivery_mode
            || !policy.effects.publish_adaptation_merge_requests
            || source.publisher_login.is_none()
        {
            return Err(invalid(
                "task was not authorized for assessment publication",
            ));
        }
        let project = self
            .config
            .projects
            .get(&task.project)
            .ok_or_else(|| invalid("project removed"))?;
        let discovery = project
            .pull_requests
            .as_ref()
            .ok_or_else(|| invalid("discovery disabled"))?;
        let handler = discovery.handlers.iter().find(|h| {
            source
                .title
                .as_ref()
                .is_some_and(|title| h.matches_pull_request(&source.author, title))
                || (source.title.is_none()
                    && h.title_regex.is_none()
                    && h.matches_pull_request(&source.author, ""))
        });
        if !project.effects.publish_adaptation_merge_requests
            || !discovery.repositories.contains(&source.repository_id)
            || handler.is_none_or(|h| {
                h.id != source.handler_id
                    || h.mode != PullRequestMode::Publish
                    || h.action != PullRequestAction::Assess
                    || h.safe_verdict_action != source.safe_verdict_action
                    || h.safe_verdict_checks != source.safe_verdict_checks
            })
        {
            return Err(outdated(
                "current configuration no longer permits publication",
            ));
        }
        if source.safe_verdict_action != SafeVerdictAction::Comment {
            let repo = &policy.repositories[&source.repository_id];
            if !matches!(
                repo.forge_provider,
                artidezi_config::model::ForgeProvider::Github
                    | artidezi_config::model::ForgeProvider::Forgejo
            ) || repo.access != RepositoryAccess::ReadWrite
                || (source.safe_verdict_action == SafeVerdictAction::Merge
                    && (!policy.effects.merge_source_merge_request_on_safe_verdict
                        || !project.effects.merge_source_merge_request_on_safe_verdict))
            {
                return Err(invalid(
                    "source approval/merge authority is absent or changed",
                ));
            }
        }
        for (id, repo) in &policy.repositories {
            // It grants nothing; only a verdict that rests on it needs it to be current.
            if repo.app_source {
                continue;
            }
            let current = project
                .repositories
                .get(id)
                .ok_or_else(|| invalid("repository removed"))?;
            let forge = self
                .config
                .forges
                .get(&repo.forge)
                .ok_or_else(|| invalid("forge removed"))?;
            if current.forge != repo.forge
                || current.remote != repo.remote
                || current.branch != repo.branch
                || forge.provider != repo.forge_provider
                || !repo
                    .forge_api_base_url
                    .as_deref()
                    .is_some_and(|url| same_api_base_url(url, &forge.api_base_url))
                || repo.forge_bot_login.as_ref() != Some(&forge.bot_login)
                || current.allowed_paths != repo.allowed_paths
                || (repo.access == RepositoryAccess::ReadWrite
                    && (current.agent_access != RepositoryAccess::ReadWrite
                        || !(if backoff {
                            self.forge(&repo.forge)?
                        } else {
                            self.forge_adapter(&repo.forge)?
                        })
                        .writes_allowed_for(&repo.remote)))
            {
                return Err(invalid(
                    "repository identity or publication permission changed",
                ));
            }
        }
        let repository = &policy.repositories[&source.repository_id];
        if Some(&self.config.forges[&repository.forge].bot_login) != source.publisher_login.as_ref()
        {
            return Err(outdated(
                "publishing bot changed; a new evaluation is required",
            ));
        }
        Ok(())
    }

    pub(crate) fn require_source_fresh(
        &self,
        task: &Task,
        policy: &ResolvedProjectPolicy,
        intake_checks: bool,
    ) -> Result<()> {
        self.require_source_authority(task, policy)?;
        let source = policy.source_pull_request.as_ref().unwrap();
        let tracked = self.db.get_pull_request_source(&source.tracking_id)?;
        if tracked.paused || tracked.last_task_id.as_deref() != Some(&task.id) {
            return Err(invalid("source is paused or a newer evaluation exists"));
        }
        let repo = &policy.repositories[&source.repository_id];
        let current = self
            .forge(&repo.forge)?
            .get_merge_request(&repo.remote, source.number)?;
        let handler = self.config.projects[&task.project]
            .pull_requests
            .as_ref()
            .unwrap()
            .handlers
            .iter()
            .find(|h| h.id == source.handler_id)
            .unwrap();
        if current.state != RemoteState::Open
            || current.source_branch != source.source_branch
            || current.target_branch != source.target_branch
            || current.author_login != source.author
            || source
                .title
                .as_ref()
                .is_some_and(|title| current.title != *title)
            || current.draft
        {
            return Err(outdated(
                "source identity, routing, title, state or draft status changed; evaluate again",
            ));
        }
        let discovery = self.config.projects[&task.project]
            .pull_requests
            .as_ref()
            .unwrap();
        if policy.repositories.iter().any(|(id, repo)| {
            repo.app_source
                && !discovery.app_sources.get(id).is_some_and(|app| {
                    self.config.forges.contains_key(&app.forge)
                        && self.config.resolve_app_source(id, app) == *repo
                })
        }) {
            return Err(outdated("app source removed or changed; evaluate again"));
        }
        if discovery
            .app_sources_for(&current.title)
            .any(|(id, _)| !policy.repositories.get(id).is_some_and(|r| r.app_source))
        {
            return Err(outdated(
                "the evaluation lacked an app source that this change needs; evaluate again",
            ));
        }
        if current.head_commit != source.input.commit {
            return Err(OrchestratorError::SourceHeadChanged {
                expected: source.input.commit.clone(),
                actual: current.head_commit,
            });
        }
        if intake_checks
            && handler.require_successful_checks
            && current.checks != artidezi_forge::ChecksState::Success
        {
            return Err(outdated("source checks changed; evaluate again"));
        }
        // Target branches may advance while the agent works. Adaptation publication replays the
        // validated commit series onto the current target and refuses conflicts; untouched
        // approvals are merged by the forge against its current target.
        Ok(())
    }

    pub(crate) fn publish_source_result(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        job: &Job,
        record: &AttemptRecord,
        result: &AgentResult,
    ) -> Result<()> {
        match self.publish_source_result_inner(task, attempt, job, record, result) {
            Err(OrchestratorError::WaitingForCi) => self.wait_for_source_ci(task),
            Err(OrchestratorError::ChecksFailed) => self.hold_for_failed_checks(task, attempt),
            Err(error) => {
                if self.reschedule_superseded_source(task, attempt, &error)? {
                    Ok(())
                } else {
                    Err(error)
                }
            }
            other => other,
        }
    }

    fn publish_source_result_inner(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        _job: &Job,
        record: &AttemptRecord,
        result: &AgentResult,
    ) -> Result<()> {
        if result.outcome == Outcome::RetryLater {
            // Nothing to deliver, and the next evaluation takes everything as it is by then.
            return self.run_postponed(task, attempt, result);
        }
        let policy: ResolvedProjectPolicy =
            serde_json::from_str(&task.policy_snapshot).map_err(|e| invalid(&e.to_string()))?;
        self.require_source_authority(task, &policy)?;
        let automatic = result.outcome == Outcome::ApproveUntouched
            && policy
                .source_pull_request
                .as_ref()
                .unwrap()
                .safe_verdict_action
                != SafeVerdictAction::Comment;
        if automatic && self.recover_completed_source_action(task, attempt, &policy)? {
            return Ok(());
        }
        self.require_source_fresh(task, &policy, !automatic)?;
        if result.outcome == Outcome::Failed {
            return self.run_failed(task, attempt, "The agent reported failure");
        }
        if result.outcome == Outcome::Proposal {
            let workflow_repositories = self.protected_repositories(&policy, record, result)?;
            if !self.workflow_publication_permitted(
                task,
                attempt,
                &policy,
                record,
                &workflow_repositories,
            )? {
                return Err(outdated(
                    "Protected CI path changes require task-specific human authorization; publication withheld",
                ));
            }
            for collection in &record.repositories {
                if !result
                    .repositories
                    .iter()
                    .any(|r| r.id == collection.id && r.changed)
                {
                    continue;
                }
                let resolved = &policy.repositories[collection.id.as_str()];
                let previous = self.db.list_events(&task.id)?.into_iter().find(|e| {
                    e.kind == "publication.planned"
                        && e.attempt_id.as_deref() == Some(&attempt.id)
                        && e.payload["repository"] == collection.id.as_str()
                });
                let plan: ProposalPlan = if let Some(event) = previous {
                    serde_json::from_value(event.payload).map_err(|e| invalid(&e.to_string()))?
                } else {
                    let (head, cache_ref) =
                        self.recreate_in_cache_rebased(resolved, collection, &attempt.id)?;
                    let source = policy.source_pull_request.as_ref().unwrap();
                    let subject = collection
                        .series
                        .as_ref()
                        .and_then(|s| s.commits.first())
                        .and_then(|c| c.message.lines().next());
                    let source_repo = &policy.repositories[&source.repository_id];
                    let same_repository = source_repo.forge_provider == resolved.forge_provider
                        && source_repo
                            .forge_api_base_url
                            .as_deref()
                            .map(canonical_api_base_url)
                            == resolved
                                .forge_api_base_url
                                .as_deref()
                                .map(canonical_api_base_url)
                        && source_repo.remote.eq_ignore_ascii_case(&resolved.remote);
                    let title = adaptation_title(
                        source.number,
                        (!same_repository).then_some(source_repo.remote.as_str()),
                        subject,
                    );
                    let plan = ProposalPlan {
                        repository: collection.id.to_string(),
                        branch: format!("artidezi/{}", task.id),
                        head,
                        cache_ref,
                        title,
                        body: format!(
                            "Adapts {} at `{}`.\n\n{}\n\n{}\n{}\n\n<!-- artidezi:proposal:{}:{} -->",
                            source.url,
                            source.input.commit,
                            summary(result),
                            evidence_section(result, resolved),
                            if source.adaptation_action == AdaptationAction::Merge {
                                "ArtiDezi merges this once its checks pass, unless a reviewer requests changes or the original change moves."
                            } else {
                                "Human review and merge are required."
                            },
                            task.id,
                            collection.id
                        ),
                    };
                    self.db.record_event(
                        Some(&task.id),
                        Some(&attempt.id),
                        "orchestrator",
                        "publication.planned",
                        serde_json::to_value(&plan).map_err(|e| invalid(&e.to_string()))?,
                    )?;
                    plan
                };
                self.publish_source_candidate(
                    task,
                    attempt,
                    &policy,
                    resolved,
                    &plan,
                    workflow_repositories.contains(collection.id.as_str()),
                )?;
            }
        }
        self.require_source_fresh(task, &policy, !automatic)?;
        let source = policy.source_pull_request.as_ref().unwrap();
        let repo = &policy.repositories[&source.repository_id];
        let marker = format!("<!-- artidezi:assessment:{} -->", task.id);
        let action = source.safe_verdict_action;
        let without_checks = automatic && self.require_source_action_ready(task, &policy)?;
        let expected_state = if automatic {
            artidezi_forge::ReviewState::Approved
        } else {
            artidezi_forge::ReviewState::Commented
        };
        let mut body = self.assessment_body(task, result, &policy, automatic, without_checks)?;
        // A planned approval fixed its body, including whether checks were absent then. Checks that
        // appeared since must not make the existing approval look foreign on resume or retry.
        if automatic
            && let Some(planned) = self.db.list_events(&task.id)?.into_iter().find(|e| {
                e.kind == "assessment.approval_planned"
                    && e.payload["head"] == serde_json::json!(source.input.commit)
            })
            && let Some(planned) = planned.payload["body"].as_str()
        {
            body = planned.to_owned();
        }
        let forge = self.forge(&repo.forge)?;
        let reviews = forge.list_reviews(&repo.remote, source.number)?;
        let matching: Vec<_> = reviews
            .iter()
            .filter(|r| {
                Some(&r.author_login) == source.publisher_login.as_ref() && r.body.contains(&marker)
            })
            .collect();
        let review = match matching.as_slice() {
            [] => {
                self.require_source_fresh(task, &policy, !automatic)?;
                // A review without a confirmation may have been lost on the way; it is posted again
                // only while the forge shows no trace of it. Once confirmed, its absence is
                // someone's decision.
                let events = self.db.list_events(&task.id)?;
                let planned = events.iter().any(|e| {
                    e.kind == "assessment.approval_planned"
                        || (e.kind == "assessment.comment_planned"
                            && e.attempt_id.as_deref() == Some(&attempt.id))
                }) || crate::holds::restarted(&events);
                let confirmed = events.iter().any(|e| {
                    e.kind == "assessment.published" && e.attempt_id.as_deref() == Some(&attempt.id)
                });
                if confirmed
                    || (planned
                        && reviews.iter().any(|r| {
                            r.body.contains(&marker)
                                || (Some(&r.author_login) == source.publisher_login.as_ref()
                                    && r.head_commit == source.input.commit
                                    && !r.body.contains("<!-- artidezi:assessment:"))
                        }))
                {
                    return Err(invalid(
                        "A prior review was published or may have been, but its matching receipt is missing; inspect the source before a new evaluation",
                    ));
                }
                if automatic {
                    let without_checks = self.require_source_action_ready(task, &policy)?;
                    self.db.record_event(
                        Some(&task.id),
                        Some(&attempt.id),
                        "orchestrator",
                        "assessment.approval_planned",
                        checks_receipt(
                            serde_json::json!({"head":source.input.commit,"body":body}),
                            without_checks,
                        ),
                    )?;
                    self.forge(&repo.forge)?.create_approval_review(
                        &repo.remote,
                        source.number,
                        &source.input.commit,
                        &body,
                    )?
                } else {
                    self.db.record_event(
                        Some(&task.id),
                        Some(&attempt.id),
                        "orchestrator",
                        "assessment.comment_planned",
                        serde_json::json!({"head":source.input.commit,"body_sha256":digest(&body)}),
                    )?;
                    self.forge(&repo.forge)?.create_comment_review(
                        &repo.remote,
                        source.number,
                        &source.input.commit,
                        &body,
                    )?
                }
            }
            // Usually one; a lost response that surfaced after it was posted again leaves several.
            [review, ..]
                if matching.iter().all(|review| {
                    review.head_commit == source.input.commit
                        && review.body == body
                        && review.state == expected_state
                }) =>
            {
                (*review).clone()
            }
            _ => {
                return Err(invalid(
                    "existing assessment review differs; refusing a duplicate",
                ));
            }
        };
        self.db.record_event(Some(&task.id), Some(&attempt.id), "orchestrator", "assessment.published", serde_json::json!({"review_id":review.id,"head":source.input.commit,"outcome":result.outcome,"state":review.state,"body_sha256":digest(&review.body)}))?;
        if automatic {
            // An approval can let another actor (e.g. Renovate) merge immediately.
            if self.recover_completed_source_action(task, attempt, &policy)? {
                return Ok(());
            }
            let without_checks = self.require_source_action_ready(task, &policy)?;
            if action == SafeVerdictAction::Merge {
                // Forgejo and Gitea refuse to merge a pull request with nothing to merge, such as
                // a reused branch whose head an earlier pull request already merged.
                if let Some(target) = self.source_head_in_target(&policy)? {
                    return self.close_contained_source(task, attempt, &policy, &target);
                }
                self.db.record_event(
                    Some(&task.id),
                    Some(&attempt.id),
                    "orchestrator",
                    "source.merge_planned",
                    checks_receipt(
                        serde_json::json!({"head":source.input.commit,"method":"merge"}),
                        without_checks,
                    ),
                )?;
                let commit = self.forge(&repo.forge)?.merge(
                    &repo.remote,
                    source.number,
                    &source.input.commit,
                    artidezi_forge::MergeMethod::Merge,
                )?;
                self.db.record_event(
                    Some(&task.id),
                    Some(&attempt.id),
                    "orchestrator",
                    "source.merge_accepted",
                    serde_json::json!({"head":source.input.commit,"commit":commit}),
                )?;
                if self.recover_completed_source_action(task, attempt, &policy)? {
                    return Ok(());
                }
                return Err(OrchestratorError::MergeUnconfirmed);
            }
        }
        self.require_source_fresh(task, &policy, !automatic)?;
        if result.outcome == Outcome::NeedsHuman {
            return self.hold_for_person(
                task,
                attempt,
                HoldReason::Question,
                "assessment published; maintainer input required",
            );
        }
        let state = if result.outcome == Outcome::Proposal {
            TaskState::AwaitingReview
        } else {
            TaskState::Done
        };
        self.db.set_task_state(&task.id, state, "orchestrator")?;
        let mut tracked = self.db.get_pull_request_source(&source.tracking_id)?;
        tracked.status = if state == TaskState::AwaitingReview {
            if source.adaptation_action == AdaptationAction::Merge {
                crate::adaptation_merge::MERGE_PENDING_STATUS
            } else {
                "Published adaptations await review"
            }
        } else if automatic {
            "Source approved; merge remains subject to repository rules"
        } else {
            "Assessment review published"
        }
        .into();
        self.db.save_pull_request_source(&tracked)?;
        Ok(())
    }

    /// Whether any reviewer's latest decision on the source requests changes.
    pub(crate) fn source_changes_requested(&self, policy: &ResolvedProjectPolicy) -> Result<bool> {
        let source = policy.source_pull_request.as_ref().unwrap();
        let repo = &policy.repositories[&source.repository_id];
        self.changes_requested(&repo.forge, &repo.remote, source.number)
    }

    /// Whether any reviewer's latest decision on a PR requests changes. Unknown review states
    /// fail closed.
    pub(crate) fn changes_requested(&self, forge: &str, remote: &str, number: u64) -> Result<bool> {
        let mut reviews = self.forge(forge)?.list_reviews(remote, number)?;
        reviews.sort_by_key(|r| r.id);
        let mut decisions = std::collections::BTreeMap::new();
        for review in reviews {
            use artidezi_forge::ReviewState;
            match review.state {
                ReviewState::Approved | ReviewState::ChangesRequested => {
                    decisions.insert(review.author_login.to_lowercase(), review.state);
                }
                ReviewState::Other => {
                    return Err(invalid("Unknown review state; maintainer input required"));
                }
                ReviewState::Commented | ReviewState::Dismissed => {}
            }
        }
        Ok(decisions
            .values()
            .any(|s| *s == artidezi_forge::ReviewState::ChangesRequested))
    }

    /// Agent judgment is only one gate. Fresh forge checks and review objections are independent.
    /// Returns true when the action may proceed only because the handler accepts a head with no
    /// forge checks at all, so the assessment is the sole evidence.
    pub(crate) fn require_source_action_ready(
        &self,
        task: &Task,
        policy: &ResolvedProjectPolicy,
    ) -> Result<bool> {
        self.require_source_fresh(task, policy, false)?;
        if self.source_changes_requested(policy)? {
            return Err(outdated(
                "A reviewer has requested changes; maintainer input required",
            ));
        }
        let source = policy.source_pull_request.as_ref().unwrap();
        let repo = &policy.repositories[&source.repository_id];
        match self
            .forge(&repo.forge)?
            .get_merge_request(&repo.remote, source.number)?
            .checks
        {
            artidezi_forge::ChecksState::Success => Ok(false),
            artidezi_forge::ChecksState::Absent
                if source.safe_verdict_checks == SafeVerdictChecks::PassingOrNone =>
            {
                Ok(true)
            }
            artidezi_forge::ChecksState::Absent => Err(outdated(
                // Reevaluation classifies this hold by its "No forge checks were reported" prefix.
                "No forge checks were reported for this head. If the repository has CI, it most likely never started (for example, a CI outage or a dropped event): re-run CI, then use Retry publication once the checks pass. A new head is assessed again anyway. Only a handler for a repository with no CI should set safe_verdict_checks: passing_or_none",
            )),
            // Skipped checks mean CI exists and chose not to run; that is not a check-less project.
            artidezi_forge::ChecksState::Inconclusive => Err(outdated(
                "No successful forge checks; human review is required for automatic source action",
            )),
            artidezi_forge::ChecksState::Pending => Err(OrchestratorError::WaitingForCi),
            artidezi_forge::ChecksState::Failure => Err(OrchestratorError::ChecksFailed),
        }
    }

    /// The fresh target commit when the target branch already contains the source head, read
    /// from the controller's own Git cache.
    fn source_head_in_target(&self, policy: &ResolvedProjectPolicy) -> Result<Option<CommitSha>> {
        let source = policy.source_pull_request.as_ref().unwrap();
        let repo = &policy.repositories[&source.repository_id];
        let forge = self.forge(&repo.forge)?;
        let target = forge.branch_head(&repo.remote, &source.target_branch)?;
        if target == source.input.commit {
            return Ok(Some(target));
        }
        let remote_ref = forge.merge_request_ref(&repo.remote, source.number)?;
        let cache = self.cache(&repo.forge, &repo.remote)?;
        let target_ref = format!("refs/heads/{}", source.target_branch);
        let source_ref = format!("refs/artidezi/discovery/{}", source.tracking_id);
        cache.fetch(
            &forge.clone_url(&repo.remote),
            &[
                &format!("+{target_ref}:{target_ref}"),
                &format!("+{remote_ref}:{source_ref}"),
            ],
            forge.git_credentials(&repo.remote)?.as_ref(),
        )?;
        let target_oid = Oid::from_str(target.as_str())?;
        let head_oid = Oid::from_str(source.input.commit.as_str())?;
        if cache.resolve(&target_ref)? != target_oid || cache.resolve(&source_ref)? != head_oid {
            return Err(artidezi_forge::ForgeError::Temporary(
                "the source or its target moved while it was read".into(),
            )
            .into());
        }
        Ok(cache
            .repo()
            .graph_descendant_of(target_oid, head_oid)?
            .then_some(target))
    }

    /// Closes an approved source whose head the target already contains, instead of a merge that
    /// would change nothing and that Forgejo refuses. The adapter checks the author, head and
    /// containment again before each write.
    fn close_contained_source(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        policy: &ResolvedProjectPolicy,
        target: &CommitSha,
    ) -> Result<()> {
        let source = policy.source_pull_request.as_ref().unwrap();
        let repo = &policy.repositories[&source.repository_id];
        self.db.record_event(
            Some(&task.id),
            Some(&attempt.id),
            "orchestrator",
            "source.close_planned",
            serde_json::json!({"head":source.input.commit,"target":target,"reason":"contained"}),
        )?;
        let comment = format!(
            "Closing without merging: `{}` already contains this pull request's head `{}` (at `{}`), so merging it would change nothing.",
            source.target_branch, source.input.commit, target
        );
        // A retry after a lost response can repeat the comment; a closed source is recovered
        // instead of closed again.
        self.forge(&repo.forge)?.close_contained_merge_request(
            &repo.remote,
            &artidezi_forge::ExpectedSource {
                number: source.number,
                author: &source.author,
                source_branch: &source.source_branch,
                target_branch: &source.target_branch,
                head: &source.input.commit,
                target,
            },
            &comment,
        )?;
        self.finish_contained_close(task, attempt, policy)
    }

    fn finish_contained_close(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        policy: &ResolvedProjectPolicy,
    ) -> Result<()> {
        let source = policy.source_pull_request.as_ref().unwrap();
        if !self.source_close_receipted(task, policy)? {
            self.db.record_event(
                Some(&task.id),
                Some(&attempt.id),
                "orchestrator",
                "source.closed",
                serde_json::json!({"head":source.input.commit,"url":source.url,"reason":"contained"}),
            )?;
        }
        self.db
            .set_task_state(&task.id, TaskState::Done, "orchestrator")?;
        let mut tracked = self.db.get_pull_request_source(&source.tracking_id)?;
        tracked.closed = true;
        tracked.status = "Source closed: its target already contained its head".into();
        self.db.save_pull_request_source(&tracked)?;
        Ok(())
    }

    /// Whether this task already recorded closing its source at the assessed head.
    fn source_close_receipted(&self, task: &Task, policy: &ResolvedProjectPolicy) -> Result<bool> {
        let source = policy.source_pull_request.as_ref().unwrap();
        Ok(self.db.list_events(&task.id)?.iter().any(|e| {
            e.kind == "source.closed" && e.payload["head"] == serde_json::json!(source.input.commit)
        }))
    }

    /// Recovery is read-only: observe a merged source after our exact approval was accepted.
    /// A lost merge response cannot prove who merged; do not invent attribution.
    pub(crate) fn recover_completed_source_action(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        policy: &ResolvedProjectPolicy,
    ) -> Result<bool> {
        self.require_source_authority(task, policy)?;
        let source = policy.source_pull_request.as_ref().unwrap();
        let tracked = self.db.get_pull_request_source(&source.tracking_id)?;
        if tracked.last_task_id.as_deref() != Some(&task.id) || tracked.paused {
            return Ok(false);
        }
        // A confirmed close is never repeated, even if someone reopened the source since.
        if self.source_close_receipted(task, policy)? {
            self.finish_contained_close(task, attempt, policy)?;
            return Ok(true);
        }
        let repo = &policy.repositories[&source.repository_id];
        let forge = self.forge(&repo.forge)?;
        let current = forge.get_merge_request(&repo.remote, source.number)?;
        // A close of a contained source whose response was lost.
        if current.state == RemoteState::Closed
            && current.head_commit == source.input.commit
            && current.source_branch == source.source_branch
            && current.target_branch == source.target_branch
            && current.author_login == source.author
            && self.db.list_events(&task.id)?.iter().any(|e| {
                e.kind == "source.close_planned"
                    && e.payload["head"] == serde_json::json!(source.input.commit)
            })
        {
            // The close may have raced a target change that the adapter could not undo.
            if self.source_head_in_target(policy)?.is_none() {
                return Err(invalid(
                    "the source was closed while its target may not contain its head; inspect it",
                ));
            }
            self.finish_contained_close(task, attempt, policy)?;
            return Ok(true);
        }
        if current.state != RemoteState::Merged
            || current.head_commit != source.input.commit
            || current.source_branch != source.source_branch
            || current.target_branch != source.target_branch
            || current.author_login != source.author
        {
            return Ok(false);
        }
        let plan = self.db.list_events(&task.id)?.into_iter().find(|e| {
            e.kind == "assessment.approval_planned"
                && e.payload["head"] == serde_json::json!(source.input.commit)
        });
        let Some(plan) = plan else {
            return Ok(false);
        };
        let matches: Vec<_> = forge
            .list_reviews(&repo.remote, source.number)?
            .into_iter()
            .filter(|r| {
                Some(&r.author_login) == source.publisher_login.as_ref()
                    && r.head_commit == source.input.commit
                    && r.body == plan.payload["body"].as_str().unwrap_or("")
                    && r.state == artidezi_forge::ReviewState::Approved
            })
            .collect();
        if matches.is_empty() {
            return Ok(false);
        }
        self.db.record_event(Some(&task.id), Some(&attempt.id), "forge", "source.merge_observed",
            serde_json::json!({"head":source.input.commit,"review_id":matches[0].id,"url":source.url}))?;
        self.db.set_task_state(&task.id, TaskState::Done, "forge")?;
        let mut tracked = self.db.get_pull_request_source(&source.tracking_id)?;
        tracked.closed = true;
        tracked.status = "Source merged after approval".into();
        self.db.save_pull_request_source(&tracked)?;
        Ok(true)
    }

    fn publish_source_candidate(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        policy: &ResolvedProjectPolicy,
        repo: &ResolvedRepository,
        plan: &ProposalPlan,
        workflow_changes: bool,
    ) -> Result<()> {
        self.require_source_fresh(task, policy, true)?;
        let forge = self.forge(&repo.forge)?;
        // A revision replaces this task's own open proposal.
        let owned = self
            .db
            .get_merge_request(&task.id, &plan.repository)?
            .filter(|mr| mr.state == MergeRequestState::Open && mr.source_branch == plan.branch);
        // Once published by this attempt, the proposal belongs to its reviewers: a repeated delivery
        // only checks it, without pushing or editing.
        let published = self.db.list_events(&task.id)?.into_iter().any(|e| {
            e.kind == "merge_request.published"
                && e.attempt_id.as_deref() == Some(&attempt.id)
                && e.payload["repository"] == plan.repository.as_str()
                && e.payload["head"] == plan.head.as_str()
        });
        let existing = forge.proposals_for_branch(&repo.remote, &plan.branch)?;
        if published
            && let [info] = existing.as_slice()
            && info.state == RemoteState::Merged
            && info.head_commit == plan.head
        {
            return Ok(());
        }
        if published || existing.iter().any(|info| info.state != RemoteState::Open) {
            return match existing.as_slice() {
                // A reviewer may take a published draft out of draft.
                [info]
                    if published && self.proposal_matches_plan(policy, repo, plan, info, true) =>
                {
                    Ok(())
                }
                _ => Err(invalid(
                    "proposal was changed, merged or closed after it was planned; refusing to recreate it",
                )),
            };
        }
        if let Some(mr) = &owned {
            // Before the first effect, so that a retry recognizes what someone changed meanwhile.
            match existing.as_slice() {
                [info]
                    if info.number == mr.number
                        && info.target_branch == repo.branch
                        && info.author_login == self.config.forges[&repo.forge].bot_login =>
                {
                    if info.title != plan.title || info.body != plan.body {
                        self.plan_proposal_update(task, attempt, &plan.repository, info)?;
                    }
                }
                _ => return Err(invalid("proposal was changed; refusing to rewrite it")),
            }
        }
        let forge = self.forge(&repo.forge)?;
        match forge.branch_head_optional(&repo.remote, &plan.branch)? {
            None => {
                let credentials = if workflow_changes {
                    forge.git_push_workflow_credentials(&repo.remote)?
                } else {
                    forge.git_push_credentials(&repo.remote)?
                };
                self.require_source_fresh(task, policy, true)?;
                self.cache(&repo.forge, &repo.remote)?.push_with_lease(
                    &forge.clone_url(&repo.remote),
                    &format!("{}:refs/heads/{}", plan.cache_ref, plan.branch),
                    credentials.as_ref(),
                    Oid::ZERO_SHA1,
                )?;
            }
            Some(head) if head == plan.head => {}
            Some(head) if owned.as_ref().is_some_and(|mr| mr.head_commit == head.0) => {
                let credentials = if workflow_changes {
                    forge.git_push_workflow_credentials(&repo.remote)?
                } else {
                    forge.git_push_credentials(&repo.remote)?
                };
                self.require_source_fresh(task, policy, true)?;
                self.cache(&repo.forge, &repo.remote)?.push_with_lease(
                    &forge.clone_url(&repo.remote),
                    &format!("+{}:refs/heads/{}", plan.cache_ref, plan.branch),
                    credentials.as_ref(),
                    Oid::from_str(head.as_str())?,
                )?;
            }
            Some(_) => return Err(invalid("proposal branch changed; refusing to overwrite it")),
        }
        self.require_source_fresh(task, policy, true)?;
        let matches = forge.proposals_for_branch(&repo.remote, &plan.branch)?;
        let info = match matches.as_slice() {
            [] => {
                self.require_source_fresh(task, policy, true)?;
                forge.create_merge_request(
                    &repo.remote,
                    &NewMergeRequest {
                        title: plan.title.clone(),
                        body: plan.body.clone(),
                        source_branch: plan.branch.clone(),
                        target_branch: repo.branch.clone(),
                        draft: policy.draft_merge_requests,
                    },
                )?
            }
            [info] if owned.is_some() && (info.title != plan.title || info.body != plan.body) => {
                self.plan_proposal_update(task, attempt, &plan.repository, info)?;
                let forge = self.forge(&repo.forge)?;
                forge.update_merge_request(&repo.remote, info.number, &plan.title, &plan.body)?;
                forge.get_merge_request(&repo.remote, info.number)?
            }
            [info] => info.clone(),
            _ => return Err(invalid("multiple proposals use the intended branch")),
        };
        if !self.proposal_matches_plan(policy, repo, plan, &info, false) {
            return Err(invalid(
                "proposal receipt differs from the durable publication plan",
            ));
        }
        self.require_source_fresh(task, policy, true)?;
        self.record_source_proposal(task, attempt, repo, plan, &info)
    }

    fn proposal_matches_plan(
        &self,
        policy: &ResolvedProjectPolicy,
        repo: &ResolvedRepository,
        plan: &ProposalPlan,
        info: &artidezi_forge::MergeRequestInfo,
        ready_allowed: bool,
    ) -> bool {
        matches_plan(&self.config, policy, repo, plan, info, ready_allowed)
    }

    /// Record receipts for proposals whose creation response was lost, when the forge shows exactly
    /// the planned proposal. Anything else stays unresolved.
    pub(crate) fn recover_source_proposal_receipts(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        policy: &ResolvedProjectPolicy,
    ) -> Result<()> {
        for event in self.db.list_events(&task.id)? {
            if event.kind != "publication.planned"
                || event.attempt_id.as_deref() != Some(&attempt.id)
            {
                continue;
            }
            let plan: ProposalPlan =
                serde_json::from_value(event.payload).map_err(|e| invalid(&e.to_string()))?;
            if self
                .db
                .get_merge_request(&task.id, &plan.repository)?
                .is_some()
            {
                continue;
            }
            let repo = &policy.repositories[&plan.repository];
            let found = self
                .forge(&repo.forge)?
                .proposals_for_branch(&repo.remote, &plan.branch)?;
            if let [info] = found.as_slice()
                && self.proposal_matches_plan(policy, repo, &plan, info, false)
            {
                self.record_source_proposal(task, attempt, repo, &plan, info)?;
            }
        }
        Ok(())
    }

    fn record_source_proposal(
        &mut self,
        task: &Task,
        attempt: &Attempt,
        repo: &ResolvedRepository,
        plan: &ProposalPlan,
        info: &artidezi_forge::MergeRequestInfo,
    ) -> Result<()> {
        self.db.upsert_merge_request(&PublishedMergeRequest {
            task_id: task.id.clone(),
            repository_id: plan.repository.clone(),
            forge: repo.forge.clone(),
            number: info.number,
            url: info.url.clone(),
            source_branch: plan.branch.clone(),
            head_commit: plan.head.0.clone(),
            state: MergeRequestState::Open,
            updated_at: Timestamp::now(),
        })?;
        self.db.record_event(Some(&task.id), Some(&attempt.id), "orchestrator", "merge_request.published", serde_json::json!({"repository":plan.repository,"number":info.number,"url":info.url,"head":plan.head}))?;
        Ok(())
    }

    pub(crate) fn require_resolved_source_proposals(&self, task: &Task) -> Result<()> {
        let policy: ResolvedProjectPolicy =
            serde_json::from_str(&task.policy_snapshot).map_err(|e| invalid(&e.to_string()))?;
        // Plans cover successful remote POSTs whose responses were lost before recording a receipt.
        for plan in self
            .db
            .list_events(&task.id)?
            .into_iter()
            .filter(|e| e.kind == "publication.planned")
        {
            let repo_id = plan.payload["repository"]
                .as_str()
                .ok_or_else(|| invalid("invalid publication plan"))?;
            let branch = plan.payload["branch"]
                .as_str()
                .ok_or_else(|| invalid("invalid publication branch"))?;
            let repo = &policy.repositories[repo_id];
            if self
                .forge(&repo.forge)?
                .proposals_for_branch(&repo.remote, branch)?
                .iter()
                .any(|mr| mr.state == RemoteState::Open)
            {
                return Err(invalid(
                    "Close or merge the existing adaptation proposals before starting another evaluation; retry publication to recover interrupted delivery",
                ));
            }
        }
        Ok(())
    }

    /// Observe human delivery without acquiring merge/tag authority or accepting a moved proposal.
    pub(crate) fn reconcile_source_task(
        &mut self,
        task: &Task,
        policy: &ResolvedProjectPolicy,
    ) -> Result<TaskState> {
        self.observe_source_proposals(task, policy, false)
    }

    pub(crate) fn recover_merged_source_proposals(
        &mut self,
        task: &Task,
        policy: &ResolvedProjectPolicy,
    ) -> Result<TaskState> {
        self.observe_source_proposals(task, policy, true)
    }

    fn observe_source_proposals(
        &mut self,
        task: &Task,
        policy: &ResolvedProjectPolicy,
        merged_only: bool,
    ) -> Result<TaskState> {
        let Some(attempt) = self.db.latest_attempt(&task.id)? else {
            return Ok(task.state);
        };
        if let Err(error) = self.require_source_authority(task, policy) {
            if error.is_temporary() {
                return Err(error);
            }
            if merged_only {
                return Ok(task.state);
            }
            self.needs_human(task, &attempt, &error.to_string())?;
            return Ok(TaskState::NeedsHuman);
        }
        let source = policy.source_pull_request.as_ref().unwrap();
        let repo = &policy.repositories[&source.repository_id];
        let current = self
            .forge(&repo.forge)?
            .get_merge_request(&repo.remote, source.number)?;
        let mut proposals = self.db.list_merge_requests(&task.id)?;
        if merged_only && current.head_commit == source.input.commit {
            return Ok(task.state);
        }
        if task.state == TaskState::NeedsHuman || merged_only {
            if attempt.state != AttemptState::Valid || proposals.is_empty() {
                return Ok(task.state);
            }
            let events = self.db.list_events(&task.id)?;
            // A revision can advance the receipt for the same proposal. The publication event
            // still proves the earlier plan was delivered to that proposal.
            if events.iter().any(|event| {
                event.kind == "publication.planned"
                    && !proposals.iter().any(|mr| {
                        event.payload["repository"] == mr.repository_id
                            && event.payload["branch"] == mr.source_branch
                            && (event.payload["head"] == mr.head_commit
                                || events.iter().any(|receipt| {
                                    receipt.kind == "merge_request.published"
                                        && receipt.payload["repository"] == mr.repository_id
                                        && receipt.payload["number"] == mr.number
                                        && receipt.payload["head"] == event.payload["head"]
                                }))
                    })
            }) {
                return Ok(task.state);
            }
        }
        for mr in &mut proposals {
            let repo = &policy.repositories[&mr.repository_id];
            let current = self
                .forge(&repo.forge)?
                .get_merge_request(&repo.remote, mr.number)?;
            if merged_only && current.state != RemoteState::Merged {
                return Ok(task.state);
            }
            if current.head_commit.as_str() != mr.head_commit
                || current.author_login != self.config.forges[&repo.forge].bot_login
                || current.source_branch != mr.source_branch
                || current.target_branch != repo.branch
            {
                if !merged_only {
                    self.needs_human(task, &attempt, PROPOSAL_CHANGED)?;
                }
                return Ok(TaskState::NeedsHuman);
            }
            mr.state = match current.state {
                RemoteState::Open => MergeRequestState::Open,
                RemoteState::Closed => MergeRequestState::Closed,
                RemoteState::Merged => MergeRequestState::Merged,
            };
            mr.updated_at = Timestamp::now();
            if !merged_only {
                self.db.upsert_merge_request(mr)?;
                if mr.state == MergeRequestState::Merged {
                    self.cleanup_proposal_branch(
                        task,
                        Some(&attempt.id),
                        policy,
                        mr,
                        Timestamp::now(),
                    );
                }
            }
        }
        if merged_only {
            for mr in &proposals {
                self.db.upsert_merge_request(mr)?;
            }
        } else {
            self.merge_ready_adaptations(task, &attempt, policy, &mut proposals)?;
        }
        if !proposals.is_empty()
            && proposals
                .iter()
                .all(|mr| mr.state == MergeRequestState::Merged)
        {
            let preserved = self.preserve_equivalent_adaptation(task, policy, &current)?;
            if merged_only {
                let mut tracked = self.db.get_pull_request_source(&source.tracking_id)?;
                if tracked.last_task_id.as_deref() != Some(&task.id) || tracked.operator_paused() {
                    return Ok(task.state);
                }
                tracked.release_hold();
                tracked.follow_up = None;
                tracked.status = if preserved && tracked.observed_head == current.head_commit.0 {
                    crate::discovery::EVALUATED_HEAD_STATUS.into()
                } else {
                    "Published adaptations merged".into()
                };
                self.db.hold_task(
                    TaskHold {
                        task_id: &task.id,
                        attempt_id: &attempt.id,
                        state: TaskState::Done,
                        event: "assessment.merged_adaptations_observed",
                        payload: serde_json::json!({}),
                        source: Some(&tracked),
                        hold: None,
                    },
                    "forge",
                )?;
                return Ok(TaskState::Done);
            }
            self.clear_delivery_hold(task)?;
            if task.state == TaskState::NeedsHuman {
                self.db
                    .set_task_state(&task.id, TaskState::Working, "orchestrator")?;
            }
            self.db.set_task_state(&task.id, TaskState::Done, "forge")?;
            if preserved {
                // Keep the stored UI status current even before discovery's next scan. This is
                // delivery of the existing adaptation, not publication against the new source.
                let mut tracked = self.db.get_pull_request_source(&source.tracking_id)?;
                if task.state == TaskState::NeedsHuman {
                    tracked.release_hold();
                    tracked.follow_up = None;
                }
                if tracked.observed_head == current.head_commit.as_str() {
                    tracked.status = crate::discovery::EVALUATED_HEAD_STATUS.into();
                    self.db.save_pull_request_source(&tracked)?;
                }
            }
            return Ok(TaskState::Done);
        }
        if current.state == RemoteState::Open
            && current.head_commit != source.input.commit
            && self.retire_superseded_adaptations(task)?
        {
            return Ok(TaskState::Closed);
        }
        let preserved = self.preserve_equivalent_adaptation(task, policy, &current)?;
        if (current.head_commit != source.input.commit && !preserved)
            || current.state != RemoteState::Open
            || proposals
                .iter()
                .any(|mr| mr.state == MergeRequestState::Closed)
        {
            self.needs_human(task, &attempt, "Source or proposal closed or changed; resolve published proposals before evaluating again")?;
            return Ok(TaskState::NeedsHuman);
        }
        if preserved && task.state == TaskState::NeedsHuman {
            // Held-task recovery has already excluded explicit pauses. Restore old stale-head
            // holds only after rechecking authority and every published proposal above. Use the
            // existing recovery transition through Working, without queuing another attempt.
            self.db
                .set_task_state(&task.id, TaskState::Working, "orchestrator")?;
            self.db
                .set_task_state(&task.id, TaskState::AwaitingReview, "orchestrator")?;
            let mut tracked = self.db.get_pull_request_source(&source.tracking_id)?;
            tracked.release_hold();
            tracked.follow_up = None;
            tracked.status = "Published adaptations await review".into();
            self.db.save_pull_request_source(&tracked)?;
        }
        Ok(TaskState::AwaitingReview)
    }

    /// Bind one human workflow-file grant to the latest validated source attempt, then retry it.
    pub fn authorize_workflow_publication(
        &mut self,
        task_id: &str,
        expected_attempt_id: &str,
        expected_record_sha256: &str,
        reason: &str,
        actor: &str,
    ) -> Result<Task> {
        if reason.trim().is_empty()
            || reason.chars().count() > 500
            || actor.trim().is_empty()
            || actor.chars().count() > 120
        {
            return Err(invalid(
                "authorization requires a named actor and a brief reason",
            ));
        }
        let task = self.db.get_task(task_id)?;
        let held_manual = matches!(task.kind, TaskKind::Manual | TaskKind::Improvement)
            && task.delivery_mode == DeliveryMode::MergeRequest;
        if task.state != TaskState::NeedsHuman || (source_of(&task)?.is_none() && !held_manual) {
            return Err(invalid(
                "only a held source assessment or manual merge request can authorize publication",
            ));
        }
        // A fix's PR and issue are on the instance its policy froze: nothing is authorized or
        // retried, and the task stays as it is, while its forge is another one.
        if let Some(reason) = self.fix_instance_changed(&task)? {
            return Err(invalid(&format!(
                "{reason}; retry once it points at the fix's instance again"
            )));
        }
        let attempt = self
            .db
            .latest_attempt(task_id)?
            .ok_or_else(|| invalid("missing attempt"))?;
        let artifact = attempt
            .attempt_record
            .as_ref()
            .ok_or_else(|| invalid("missing attempt record"))?;
        if attempt.id != expected_attempt_id
            || attempt.state != AttemptState::Valid
            || artifact.sha256 != expected_record_sha256
        {
            return Err(invalid(
                "authorization does not match the latest validated attempt record",
            ));
        }
        let policy: ResolvedProjectPolicy =
            serde_json::from_str(&task.policy_snapshot).map_err(|e| invalid(&e.to_string()))?;
        if policy.source_pull_request.is_some() {
            self.require_source_authority(&task, &policy)?;
        }
        let record: AttemptRecord = self.artifacts.get_json(artifact)?;
        let result: AgentResult = self.artifacts.get_json(
            attempt
                .result
                .as_ref()
                .ok_or_else(|| invalid("missing result"))?,
        )?;
        if result.outcome != Outcome::Proposal {
            return Err(invalid(
                "workflow publication authorization requires a proposal",
            ));
        }
        let repositories = self.protected_repositories(&policy, &record, &result)?;
        if repositories.is_empty() {
            return Err(invalid(
                "the validated proposal has no protected CI path changes",
            ));
        }
        if self.workflow_publication_authorized(&task, &attempt)? {
            return Err(invalid(
                "this attempt is already authorized; use ordinary publication retry",
            ));
        }
        let source_head = policy
            .source_pull_request
            .as_ref()
            .map(|source| source.input.commit.clone());
        self.db.record_event(
            Some(task_id),
            Some(&attempt.id),
            actor.trim(),
            "publication.workflow_authorized",
            serde_json::json!({
                "attempt_record_sha256": artifact.sha256,
                "source_head": source_head,
                "repositories": repositories,
                "reason": reason.trim(),
            }),
        )?;
        self.retry_publication(task_id, actor.trim())
    }

    /// Explicit recovery of a validated source result; never invokes a new worker or promotes a dry run.
    pub fn retry_publication(&mut self, task_id: &str, actor: &str) -> Result<Task> {
        let mut task = self.db.get_task(task_id)?;
        let Some(source) = source_of(&task)? else {
            return self.retry_manual_publication(task_id, actor);
        };
        if !crate::publish::holds_publication(&task) || source.publisher_login.is_none() {
            return Err(invalid("only held publication tasks can retry publication"));
        }
        let attempt = self
            .db
            .latest_attempt(task_id)?
            .ok_or_else(|| invalid("missing attempt"))?;
        if attempt.state != AttemptState::Valid {
            return Err(invalid("retry requires a validated result"));
        }
        let record: AttemptRecord = self.artifacts.get_json(
            attempt
                .attempt_record
                .as_ref()
                .ok_or_else(|| invalid("missing record"))?,
        )?;
        let result: AgentResult = self.artifacts.get_json(
            attempt
                .result
                .as_ref()
                .ok_or_else(|| invalid("missing result"))?,
        )?;
        if !crate::publish::retries_outcome(task.kind, result.outcome) {
            return Err(invalid(
                "agent needs a new decision, not a publication retry",
            ));
        }
        let mut tracked = self.db.get_pull_request_source(&source.tracking_id)?;
        if tracked.last_task_id.as_deref() != Some(task_id) {
            return Err(invalid("newer source evaluation exists"));
        }
        let job = self.load_job(&attempt)?;
        let policy: ResolvedProjectPolicy =
            serde_json::from_str(&task.policy_snapshot).map_err(|e| invalid(&e.to_string()))?;
        self.require_source_authority(&task, &policy)?;
        tracked.release_hold();
        // At once, so that a crash leaves either the hold or an interrupted delivery.
        self.db.hold_task(
            TaskHold {
                task_id,
                attempt_id: &attempt.id,
                state: TaskState::Working,
                event: "publication.retry_requested",
                payload: serde_json::json!({}),
                source: Some(&tracked),
                hold: None,
            },
            actor,
        )?;
        task.state = TaskState::Working;
        if let Err(error) = self.publish_source_result(&task, &attempt, &job, &record, &result) {
            self.delivery_failed(
                &task,
                &attempt,
                &error,
                &format!("publication retry withheld: {error}"),
            )?;
            self.persist_forge_backoffs()?;
            // A moved source may have been retired into a fresh evaluation instead.
            if !matches!(
                self.db.get_task(task_id)?.state,
                TaskState::WaitingToRetry | TaskState::Closed
            ) {
                return Err(error);
            }
        }
        self.persist_forge_backoffs()?;
        Ok(self.db.get_task(task_id)?)
    }
}

/// Whether `info` is exactly the proposal `plan` describes, by ArtiDezi's bot.
fn matches_plan(
    config: &artidezi_config::Config,
    policy: &ResolvedProjectPolicy,
    repo: &ResolvedRepository,
    plan: &ProposalPlan,
    info: &artidezi_forge::MergeRequestInfo,
    ready_allowed: bool,
) -> bool {
    // Forgejo marks drafts in the title.
    let title = info
        .title
        .strip_prefix("WIP: ")
        .filter(|_| policy.draft_merge_requests)
        .unwrap_or(&info.title);
    info.author_login == config.forges[&repo.forge].bot_login
        && info.source_branch == plan.branch
        && info.target_branch == repo.branch
        && info.head_commit == plan.head
        && info.body == plan.body
        && title == plan.title
        && info.state == RemoteState::Open
        && (info.draft == policy.draft_merge_requests || (ready_allowed && !info.draft))
}

/// Read-only: what the forge shows of a verdict that `attempt_id` planned to deliver but has
/// no receipt for, such as a review posted just before a crash. A review counts only with the
/// plan's exact body at the assessed head, a merge only of the assessed head, and adaptations
/// only when every planned one exists as planned, in any state. `None` when nothing was
/// planned or the forge shows no such delivery; a failed read is an error. Improvement
/// reporting asks this, so its reads use that reporting's lane and never set the forge's own
/// backoff, which approvals and merges wait for. `client` gives the client of a repository of the
/// task's policy, by its ID.
pub(crate) fn observe_unreceipted_delivery<'a>(
    config: &artidezi_config::Config,
    db: &artidezi_store::Db,
    client: impl Fn(&str) -> Result<Box<dyn artidezi_forge::ImprovementClient + 'a>>,
    task: &Task,
    attempt_id: &str,
) -> Result<Option<serde_json::Value>> {
    let policy: ResolvedProjectPolicy =
        serde_json::from_str(&task.policy_snapshot).map_err(|e| invalid(&e.to_string()))?;
    let Some(source) = policy.source_pull_request.as_ref() else {
        return Ok(None);
    };
    let repo = &policy.repositories[&source.repository_id];
    let events: Vec<Event> = db
        .list_events(&task.id)?
        .into_iter()
        .filter(|event| event.attempt_id.as_deref() == Some(attempt_id))
        .collect();
    let head = serde_json::json!(source.input.commit);
    let planned_review = events.iter().find_map(|event| {
        if event.payload["head"] != head {
            return None;
        }
        match event.kind.as_str() {
            "assessment.comment_planned" => {
                event.payload["body_sha256"].as_str().map(str::to_owned)
            }
            "assessment.approval_planned" => event.payload["body"].as_str().map(digest),
            _ => None,
        }
    });
    if let Some(planned) = planned_review {
        let marker = format!("<!-- artidezi:assessment:{} -->", task.id);
        if let Some(review) = client(&source.repository_id)?
            .list_reviews(&repo.remote, source.number)?
            .into_iter()
            .find(|review| {
                Some(&review.author_login) == source.publisher_login.as_ref()
                    && review.head_commit == source.input.commit
                    && review.body.contains(&marker)
                    && digest(&review.body) == planned
            })
        {
            return Ok(Some(
                serde_json::json!({"kind": "review", "review_id": review.id}),
            ));
        }
    }
    if events
        .iter()
        .any(|event| event.kind == "source.merge_planned" && event.payload["head"] == head)
    {
        let current =
            client(&source.repository_id)?.get_merge_request(&repo.remote, source.number)?;
        if current.state == RemoteState::Merged && current.head_commit == source.input.commit {
            return Ok(Some(
                serde_json::json!({"kind": "merge", "number": source.number}),
            ));
        }
    }
    let plans = events
        .iter()
        .filter(|event| event.kind == "publication.planned")
        .map(|event| serde_json::from_value::<ProposalPlan>(event.payload.clone()))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| invalid(&e.to_string()))?;
    if plans.is_empty() {
        return Ok(None);
    }
    let receipted: BTreeSet<&str> = events
        .iter()
        .filter(|event| event.kind == "merge_request.published")
        .filter_map(|event| event.payload["repository"].as_str())
        .collect();
    let mut found = Vec::new();
    for plan in &plans {
        if receipted.contains(plan.repository.as_str()) {
            continue;
        }
        let repo = policy
            .repositories
            .get(&plan.repository)
            .ok_or_else(|| invalid("planned repository is absent from frozen policy"))?;
        // A proposal closed or merged since was still delivered.
        let matching = client(&plan.repository)?
            .proposals_for_branch(&repo.remote, &plan.branch)?
            .into_iter()
            .find(|info| {
                let mut open = info.clone();
                open.state = RemoteState::Open;
                matches_plan(config, &policy, repo, plan, &open, true)
            });
        let Some(info) = matching else {
            return Ok(None);
        };
        found.push(serde_json::json!({"repository": plan.repository, "number": info.number}));
    }
    Ok(Some(
        serde_json::json!({"kind": "proposals", "proposals": found}),
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use artidezi_config::model::ForgeProvider;
    use artidezi_contract::result::{
        Evidence, EvidenceKind, ResultRepository, RiskHint, RiskLevel,
    };

    #[test]
    fn adaptation_title_names_the_source_pull_request() {
        assert_eq!(
            adaptation_title(3, None, Some("Update alpine to v3.24.4")),
            "Adapt #3: Update alpine to v3.24.4"
        );
        assert_eq!(
            adaptation_title(3, Some("org/role"), Some("Adapt the consumer")),
            "Adapt org/role#3: Adapt the consumer"
        );
        assert_eq!(adaptation_title(3, None, Some("  ")), "Adapt #3");
        assert_eq!(adaptation_title(3, None, None), "Adapt #3");
        assert_eq!(
            adaptation_title(3, None, Some("Ping @someone")),
            "Adapt #3: Ping @\u{200b}someone"
        );
        // Multibyte subjects are cut at a character boundary within the forge's byte limit.
        let long = adaptation_title(3, None, Some(&"é".repeat(200)));
        assert!(long.len() <= 250 && long.ends_with('…'));
        assert!(long.starts_with("Adapt #3: éé"));
    }

    #[test]
    fn evidence_source_handles_a_non_ascii_commit_segment() {
        let rendered = evidence_source(
            "https://forge.invalid/a/b/commit/aééééééééééééé",
            &repository("a/b"),
        );
        assert!(rendered.contains("aéééééééééé"));
    }

    fn repository(remote: &str) -> ResolvedRepository {
        ResolvedRepository {
            forge: "local".into(),
            forge_provider: ForgeProvider::Forgejo,
            forge_api_base_url: None,
            forge_bot_login: None,
            remote: remote.into(),
            branch: "main".into(),
            description: String::new(),
            access: RepositoryAccess::ReadWrite,
            setup_recipe: vec![],
            verification_recipe: vec![],
            allowed_paths: None,
            tagging: None,
            app_source: false,
        }
    }

    #[test]
    fn formats_local_and_foreign_commit_evidence_as_distinct_links() {
        let local = repository("example/app");
        assert_eq!(
            evidence_source(
                "https://forge.example/example/app/commit/abcdef0123456789",
                &local
            ),
            "[example/app](https://forge.example/example/app) @ [abcdef012345](https://forge.example/example/app/commit/abcdef0123456789)"
        );
        assert_eq!(
            evidence_source(
                "https://github.com/example/upstream/commit/abcdef0123456789",
                &local
            ),
            "[example/upstream](https://github.com/example/upstream) @ [abcdef012345](https://github.com/example/upstream/commit/abcdef0123456789)"
        );
    }

    #[test]
    fn review_evidence_stays_readable_and_collapsed_without_losing_items() {
        let mut result = AgentResult {
            schema_version: 1,
            outcome: Outcome::ApproveUntouched,
            summary: "Approve unchanged.".into(),
            risk_hint: Some(RiskHint {
                level: RiskLevel::Low,
                rationale: "The checked path is narrow.".into(),
            }),
            evidence: vec![Evidence {
                kind: EvidenceKind::LocalCheck,
                source: "git diff base...refs/artidezi/inputs/source-pr".into(),
                note: "The PR changes only `matrix_synapse_version`; [target evidence](https://example.invalid/commit/abc) confirms `device_id`. <b>not HTML</b>".into(),
            }],
            repositories: vec![ResultRepository {
                id: "role".into(),
                changed: false,
                head_commit: None,
                tag_proposal: None,
            }],
            questions_for_human: vec![],
            retry_reason: None,
            retry_hint: None,
            notes_for_next_attempt: None,
        };
        for index in 2..=9 {
            result.evidence.push(Evidence {
                kind: EvidenceKind::Other,
                source: format!("check {index}"),
                note: format!("Evidence {index}"),
            });
        }

        let body = evidence_section(&result, &repository("example/app"));
        assert!(body.starts_with("<details>\n<summary>Evidence (9 items)</summary>"));
        assert!(body.contains("`matrix_synapse_version`"));
        assert!(body.contains("[target evidence](https://example.invalid/commit/abc)"));
        assert!(body.contains("`device_id`"));
        assert!(body.contains("&lt;b&gt;not HTML&lt;/b&gt;"));
        assert!(body.contains("` git diff base...refs/artidezi/inputs/source-pr `"));
        assert!(
            body.contains("Evidence 9"),
            "collapsed output must retain every item"
        );
        assert!(body.ends_with("\n</details>\n"));
    }

    #[test]
    fn review_summary_labels_risk_and_questions_for_humans() {
        let result: AgentResult = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "outcome": "needs_human",
            "summary": "A decision is required.",
            "risk_hint": {"level": "medium", "rationale": "Compatibility is uncertain."},
            "repositories": [{"id": "role", "changed": false}],
            "questions_for_human": ["Should `legacy_option` remain supported?"]
        }))
        .unwrap();
        let body = summary(&result);
        assert!(body.contains("**Agent-assessed risk: Medium.**"));
        assert!(
            body.contains("### Maintainer question\n\n- Should `legacy_option` remain supported?")
        );
    }

    /// Every destination a Markdown parser reads in `markdown`: of links, images and reference
    /// definitions.
    pub(crate) fn parsed_destinations(markdown: &str) -> Vec<String> {
        use pulldown_cmark::{Event, Options, Parser, Tag};
        let mut parser = Parser::new_ext(markdown, Options::all());
        let mut destinations = Vec::new();
        for event in parser.by_ref() {
            if let Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) = event {
                destinations.push(dest_url.to_string());
            }
        }
        destinations.extend(
            parser
                .reference_definitions()
                .iter()
                .map(|(_, definition)| definition.dest.to_string()),
        );
        destinations
    }

    /// Asserts that a parser reads only HTTP(S) destinations in `markdown`, and returns them.
    pub(crate) fn assert_http_only(markdown: &str) -> Vec<String> {
        let destinations = parsed_destinations(markdown);
        for destination in &destinations {
            let lower = destination.to_ascii_lowercase();
            assert!(
                lower.starts_with("https://") || lower.starts_with("http://"),
                "{destination:?} in {markdown:?}"
            );
        }
        destinations
    }

    #[test]
    fn prose_links_only_to_http_as_a_parser_reads_it() {
        // Markdown allows only spaces, tabs and a line ending around a destination: any other
        // Unicode whitespace belongs to it and makes it relative.
        for space in [
            '\u{00a0}', '\u{1680}', '\u{2000}', '\u{2003}', '\u{2009}', '\u{200a}', '\u{2028}',
            '\u{2029}', '\u{202f}', '\u{205f}', '\u{3000}', '\u{0085}', '\u{000b}', '\u{000c}',
        ] {
            for input in [
                format!("[x]({space}<https://example.org/a>)"),
                format!("[x]({space}https://example.org/a)"),
                format!("[x](<{space}https://example.org/a>)"),
                format!("![x]({space}<https://example.org/a>)"),
                format!("[x]\n\n[x]:{space}<https://example.org/a>"),
                format!("[x]\n\n[x]: {space}https://example.org/a"),
            ] {
                assert_http_only(&markdown_prose(&input, 4096));
                assert_http_only(&plain_note(&input));
            }
        }
        // The links the string checks keep still link, as the parser reads them.
        assert_eq!(
            assert_http_only(&markdown_prose(
                "[a](<https://example.org/a>) [b]( <https://example.org/b> \"t\")\n\n\
                 [c]: <https://example.org/c>",
                4096
            )),
            [
                "https://example.org/a",
                "https://example.org/b",
                "https://example.org/c"
            ]
        );
        // The earlier reference-definition and angle-bracket cases.
        for input in [
            "Read the [guide][g], [g] or [g][].\n\n[g]: ../../settings\n    [h]: /settings \"t\"\n> [i]:\n> ../x\n- [j]:\t<../y>\n[k]: <https://example.org/k>\n[l]: HTTPS://example.org/l",
            "[a](<https://example.org/a>) [b]( <https://example.org/b> \"t\") [c](<../c>) \
             [d](<https://example.org/d d>) [e](<javascript:alert(1)>)\n\
             [f]: <https://example.org/f>\n[g]:\t<https://example.org/g g>\n[h]: <../h>",
            "<../../settings> [a]\n(../b) [c](\n../d) [e](\n\n../f)\n[g]:\n\n../h\n[i]:\n  ../j\n\n[i] [g]",
            "[a [b]](../x) [c\\](../y) [d](https://example.org/(../z)) ![e](data:image/png;base64,AA)",
        ] {
            assert_http_only(&markdown_prose(input, 4096));
            assert_http_only(&plain_note(input));
        }

        // When the parser finds a destination the string checks let through, every link of the
        // text is broken, keeping its text.
        let checked = checked_links(
            "See [a](../x), [b](https://example.org/b) and\n\n[c]: /y".into(),
            code_block,
        );
        assert!(parsed_destinations(&checked).is_empty(), "{checked}");
        assert!(checked.contains("&#91;a&#93;(../x)"), "{checked}");
        // Code is the last resort, and forms no link either.
        assert!(parsed_destinations(&code_block("[a](../x)\n```\n[b]: /y")).is_empty());
        assert!(parsed_destinations(&inline_code("[a](../x) `` [b]", usize::MAX)).is_empty());
    }

    #[test]
    fn prose_escapes_html_mentions_and_links_other_than_http() {
        let prose = markdown_prose(
            "Ask @ann.\n\n<!-- artidezi:improvement:x -->\nSee [notes](https://example.org/n), [local](README.md) and [bad]( javascript:alert(1)).",
            4096,
        );
        assert!(prose.contains("Ask @\u{200b}ann.\n\n"));
        assert!(prose.contains("&lt;!\u{200b}-- artidezi:improvement:x --&gt;"));
        assert!(prose.contains("[notes](https://example.org/n)"));
        assert!(prose.contains("[local]\u{200b}(README.md)"));
        assert!(prose.contains("[bad]\u{200b}( javascript:"));

        // Reference definitions, at any indentation or with the destination on the next line,
        // are held to the same allowlist; their uses then link nowhere.
        let prose = markdown_prose(
            "Read the [guide][g], [g] or [g][].\n\n[g]: ../../settings\n    [h]: /settings \"t\"\n> [i]:\n> ../x\n- [j]:\t<../y>\n[k]: <https://example.org/k>\n[l]: HTTPS://example.org/l",
            4096,
        );
        assert!(prose.contains("[guide][g], [g] or [g][]."));
        assert!(prose.contains("[g]\u{200b}: ../../settings"));
        assert!(prose.contains("    [h]\u{200b}: /settings"));
        assert!(prose.contains("&gt; [i]\u{200b}:\n"));
        assert!(prose.contains("- [j]\u{200b}:\t../y\n"));
        assert!(prose.contains("[k]: https://example.org/k\n"));
        assert!(prose.contains("[l]: HTTPS://example.org/l"));

        // Escaped angle brackets no longer delimit a destination: Markdown would render
        // `&lt;https://…&gt;` as a relative link. Delimited destinations are unwrapped before
        // escaping, and any that cannot be are held to the allowlist like other relative ones.
        let prose = markdown_prose(
            "[a](<https://example.org/a>) [b]( <https://example.org/b> \"t\") [c](<../c>) \
             [d](<https://example.org/d d>) [e](<javascript:alert(1)>)\n\
             [f]: <https://example.org/f>\n[g]:\t<https://example.org/g g>\n[h]: <../h>",
            4096,
        );
        assert!(prose.contains("[a](https://example.org/a)"), "{prose}");
        assert!(
            prose.contains("[b]( https://example.org/b \"t\")"),
            "{prose}"
        );
        assert!(prose.contains("[c]\u{200b}(../c)"), "{prose}");
        assert!(
            prose.contains("[d]\u{200b}(&lt;https://example.org/d d&gt;)"),
            "{prose}"
        );
        assert!(prose.contains("[e]\u{200b}(javascript:"), "{prose}");
        assert!(prose.contains("[f]: https://example.org/f\n"), "{prose}");
        assert!(
            prose.contains("[g]\u{200b}:\t&lt;https://example.org/g g&gt;"),
            "{prose}"
        );
        assert!(prose.contains("[h]\u{200b}: ../h"), "{prose}");
        assert!(!prose.contains("](&lt;https") && !prose.contains("]: &lt;https"));
        // Autolinks cannot form: their angle brackets are escaped.
        assert!(markdown_prose("<../../settings>", 100).contains("&lt;../../settings&gt;"));

        // Evidence notes, shared by reviews, hold links to the same allowlist.
        let note =
            plain_note("See [a](../../settings), [b][g] [g]: /x and [c](https://example.org).");
        assert!(note.contains("[a]\u{200b}(../../settings)"));
        assert!(note.contains("[g]\u{200b}: /x"));
        assert!(note.contains("[c](https://example.org)"));
        let note =
            plain_note("See [a](<https://example.org/a b>) and [b]: <https://example.org/b>");
        assert!(
            note.contains("[a]\u{200b}(&lt;https://example.org/a b&gt;)"),
            "{note}"
        );
        assert!(note.contains("[b]: https://example.org/b"), "{note}");
    }
}
