// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Improvement findings: debt an assessment noticed next to its verdict.
//!
//! A job that offers improvements carries a [`JobImprovements`] section. The agent then writes
//! `improvements.json` ([`ImprovementsDocument`]) beside `result.json`. The document travels apart
//! from the attempt's artifacts and never affects the verdict: a document that fails validation is
//! dropped as a whole.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::common::{RepositoryId, SCHEMA_VERSION};
use crate::result::Evidence;
use crate::time::Timestamp;
use crate::validate::Problem;

/// Largest `improvements.json` the supervisor offers and the controller accepts.
pub const IMPROVEMENTS_MAX_BYTES: u64 = 256 * 1024;
/// Highest configurable runaway limit for findings of one review.
pub const MAX_ISSUES_PER_REVIEW: u32 = 50;
pub const TITLE_MAX_CHARS: usize = 120;
/// Limit of `what`, `why`, `suggested_fix` and `new_evidence`.
pub const TEXT_MAX_BYTES: usize = 4 * 1024;
pub const MAX_ANCHORS: usize = 20;
pub const MAX_EVIDENCE: usize = 5;
/// Snapshot bounds: open issues per repository, body excerpt bytes per issue and serialized total.
pub const SNAPSHOT_MAX_ISSUES_PER_REPOSITORY: usize = 100;
pub const SNAPSHOT_MAX_BODY_BYTES: usize = 2 * 1024;
pub const SNAPSHOT_MAX_TOTAL_BYTES: usize = 96 * 1024;
/// The part of the total that open issues may fill; closed issues fill the rest.
pub const SNAPSHOT_MAX_OPEN_BYTES: usize = 64 * 1024;
/// Closed issues per repository, and how long ago they may have closed.
pub const SNAPSHOT_MAX_CLOSED_PER_REPOSITORY: usize = 50;
pub const SNAPSHOT_CLOSED_DAYS: i64 = 180;
const PATH_MAX_BYTES: usize = 1024;
const ANCHOR_MAX_BYTES: usize = 512;
pub const SNAPSHOT_TITLE_MAX_BYTES: usize = 1024;
pub const SNAPSHOT_AUTHOR_MAX_BYTES: usize = 256;

/// How much debt the agent is asked to report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImprovementLevel {
    /// Debt in what the assessed change touches or makes worse, and debt that breaks on a coming
    /// update: deprecations and dated removals, also in security-relevant configuration.
    Important,
    /// Also pre-existing bugs and debt the change does not touch, and smaller cleanups such as
    /// stale comments and settings without effect.
    Thorough,
}

/// The `improvements` section of a job (schema version 5 and later).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobImprovements {
    pub level: ImprovementLevel,
    /// Trusted project guidance added to the level's prompt section.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instructions: String,
    /// Runaway limit: a document with more entries is rejected as a whole.
    pub max_issues: u32,
    /// Repositories that may receive issues. Findings elsewhere are not reported.
    pub repositories: Vec<RepositoryId>,
    /// Issues carrying the improvement label when the task was prepared: the open ones, and those
    /// closed recently without a fix (since job schema version 6). Untrusted forge data. Absent
    /// when no listing was taken; `covered` and `reraises` then have nothing to name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<IssueSnapshot>,
}

/// A bounded, point-in-time listing of labelled issues: open ones newest first, closed ones
/// newest closed first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IssueSnapshot {
    pub repositories: Vec<SnapshotRepository>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SnapshotRepository {
    pub id: RepositoryId,
    /// Open issues.
    pub issues: Vec<SnapshotIssue>,
    /// Open labelled issues left out to stay within the bounds.
    #[serde(default)]
    pub omitted: u32,
    /// Issues that closed in the last [`SNAPSHOT_CLOSED_DAYS`] days without a fix ArtiDezi knows
    /// of, each with its `closed_at`. Since job schema version 6.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closed: Vec<SnapshotIssue>,
    /// Such closed issues left out to stay within the bounds.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub closed_omitted: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SnapshotIssue {
    pub number: u64,
    pub title: String,
    pub author: String,
    /// Whether ArtiDezi opened this issue for one of its findings.
    pub opened_by_artidezi: bool,
    /// The beginning of the issue's body.
    pub body: String,
    #[serde(default)]
    pub body_truncated: bool,
    /// When a closed issue closed; absent for open ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<Timestamp>,
}

impl IssueSnapshot {
    /// Whether the snapshot lists `number` as an open issue of `repository`.
    pub fn contains(&self, repository: &RepositoryId, number: u64) -> bool {
        self.repositories
            .iter()
            .filter(|r| &r.id == repository)
            .any(|r| r.issues.iter().any(|issue| issue.number == number))
    }

    /// The closed issue `number` of `repository`, if the snapshot lists it.
    pub fn closed_issue(&self, repository: &RepositoryId, number: u64) -> Option<&SnapshotIssue> {
        self.repositories
            .iter()
            .filter(|r| &r.id == repository)
            .flat_map(|r| &r.closed)
            .find(|issue| issue.number == number)
    }
}

/// `improvements.json`: the agent's findings. Every field is untrusted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImprovementsDocument {
    pub schema_version: u32,
    /// Empty when the agent found nothing.
    pub improvements: Vec<Finding>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Finding {
    /// Debt that no snapshot issue covers yet.
    New(NewFinding),
    /// Debt an existing snapshot issue already describes.
    Covered(CoveredFinding),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewFinding {
    pub repository: RepositoryId,
    /// One line, at most 120 characters.
    pub title: String,
    pub what: String,
    pub why: String,
    /// Stable anchors: a file plus a setting, function, class or heading.
    #[serde(rename = "where")]
    pub locations: Vec<Anchor>,
    pub suggested_fix: String,
    #[serde(default)]
    pub evidence: Vec<Evidence>,
    /// A closed snapshot issue of the same repository that this finding raises again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reraises: Option<u64>,
    /// With `reraises`: what is new since that issue closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_evidence: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Anchor {
    /// Relative to the repository root.
    pub path: String,
    pub anchor: String,
    /// Line at the assessed commit, as a hint only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CoveredFinding {
    pub repository: RepositoryId,
    /// Number of an issue in the job's snapshot.
    pub issue: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_evidence: Option<String>,
}

impl Finding {
    pub fn repository(&self) -> &RepositoryId {
        match self {
            Self::New(finding) => &finding.repository,
            Self::Covered(finding) => &finding.repository,
        }
    }
}

fn problem(msg: impl Into<String>) -> Problem {
    Problem(msg.into())
}

/// Decodes `improvements.json`, refusing documents above the size limit.
pub fn decode_improvements(bytes: &[u8]) -> Result<ImprovementsDocument, Problem> {
    if bytes.len() as u64 > IMPROVEMENTS_MAX_BYTES {
        return Err(problem(format!(
            "improvements.json is above the {IMPROVEMENTS_MAX_BYTES} byte limit"
        )));
    }
    serde_json::from_slice(bytes)
        .map_err(|e| problem(format!("improvements.json is not valid: {e}")))
}

/// Checks a job's improvements section, including the snapshot's bounds.
pub fn validate_job_improvements(
    section: &JobImprovements,
    job_repositories: &BTreeSet<&RepositoryId>,
) -> Vec<Problem> {
    let mut problems = Vec::new();
    if !(1..=MAX_ISSUES_PER_REVIEW).contains(&section.max_issues) {
        problems.push(problem(format!(
            "improvements.max_issues must be 1 to {MAX_ISSUES_PER_REVIEW}"
        )));
    }
    if section.repositories.is_empty() {
        problems.push(problem("improvements.repositories must not be empty"));
    }
    let mut seen = BTreeSet::new();
    for id in &section.repositories {
        if !seen.insert(id) {
            problems.push(problem(format!(
                "improvements repository {id} is listed twice"
            )));
        }
        if !job_repositories.contains(id) {
            problems.push(problem(format!(
                "improvements repository {id} is not part of the job"
            )));
        }
    }
    if let Some(snapshot) = &section.snapshot {
        let total = serde_json::to_vec(snapshot).map_or(usize::MAX, |bytes| bytes.len());
        if total > SNAPSHOT_MAX_TOTAL_BYTES {
            problems.push(problem(format!(
                "improvements snapshot is above {SNAPSHOT_MAX_TOTAL_BYTES} bytes"
            )));
        }
        let mut listed = BTreeSet::new();
        for repository in &snapshot.repositories {
            if !seen.contains(&repository.id) || !listed.insert(&repository.id) {
                problems.push(problem(format!(
                    "improvements snapshot repository {} must be listed once among the improvements repositories",
                    repository.id
                )));
            }
            if repository.issues.len() > SNAPSHOT_MAX_ISSUES_PER_REPOSITORY {
                problems.push(problem(format!(
                    "improvements snapshot of {} lists more than {SNAPSHOT_MAX_ISSUES_PER_REPOSITORY} issues",
                    repository.id
                )));
            }
            if repository.closed.len() > SNAPSHOT_MAX_CLOSED_PER_REPOSITORY {
                problems.push(problem(format!(
                    "improvements snapshot of {} lists more than {SNAPSHOT_MAX_CLOSED_PER_REPOSITORY} closed issues",
                    repository.id
                )));
            }
            let open = repository.issues.iter().map(|issue| (issue, false));
            let closed = repository.closed.iter().map(|issue| (issue, true));
            for (issue, closed) in open.chain(closed) {
                if issue.closed_at.is_some() != closed {
                    problems.push(problem(format!(
                        "improvements snapshot issue {}#{} needs closed_at exactly when it is listed as closed",
                        repository.id, issue.number
                    )));
                }
                if issue.body.len() > SNAPSHOT_MAX_BODY_BYTES
                    || issue.title.len() > SNAPSHOT_TITLE_MAX_BYTES
                    || issue.author.len() > SNAPSHOT_AUTHOR_MAX_BYTES
                {
                    problems.push(problem(format!(
                        "improvements snapshot issue {}#{} is above its field limits",
                        repository.id, issue.number
                    )));
                }
            }
        }
    }
    problems
}

fn text_problem(problems: &mut Vec<Problem>, index: usize, field: &str, value: &str) {
    if value.trim().is_empty() {
        problems.push(problem(format!(
            "improvement {index}: {field} must not be empty"
        )));
    } else if value.len() > TEXT_MAX_BYTES {
        problems.push(problem(format!(
            "improvement {index}: {field} is above {TEXT_MAX_BYTES} bytes"
        )));
    }
}

fn relative_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= PATH_MAX_BYTES
        && !path.starts_with('/')
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| part != "..")
}

/// Checks a findings document against the job section that offered it. Any problem rejects the
/// whole document.
pub fn validate_improvements(
    section: &JobImprovements,
    document: &ImprovementsDocument,
) -> Vec<Problem> {
    let mut problems = Vec::new();
    if document.schema_version != SCHEMA_VERSION {
        problems.push(problem(format!(
            "improvements schema_version {} is not the supported {SCHEMA_VERSION}",
            document.schema_version
        )));
    }
    if document.improvements.len() > section.max_issues as usize {
        problems.push(problem(format!(
            "{} improvements are above the limit of {}",
            document.improvements.len(),
            section.max_issues
        )));
        return problems;
    }
    for (index, finding) in document.improvements.iter().enumerate() {
        if !section.repositories.contains(finding.repository()) {
            problems.push(problem(format!(
                "improvement {index}: repository {} may not receive issues",
                finding.repository()
            )));
        }
        match finding {
            Finding::New(finding) => {
                let title = finding.title.trim();
                if title.is_empty()
                    || finding.title.chars().count() > TITLE_MAX_CHARS
                    || finding.title.chars().any(char::is_control)
                {
                    problems.push(problem(format!(
                        "improvement {index}: title must be one nonempty line of at most {TITLE_MAX_CHARS} characters"
                    )));
                }
                text_problem(&mut problems, index, "what", &finding.what);
                text_problem(&mut problems, index, "why", &finding.why);
                text_problem(
                    &mut problems,
                    index,
                    "suggested_fix",
                    &finding.suggested_fix,
                );
                if finding.locations.is_empty() || finding.locations.len() > MAX_ANCHORS {
                    problems.push(problem(format!(
                        "improvement {index}: where needs 1 to {MAX_ANCHORS} anchors"
                    )));
                }
                for anchor in &finding.locations {
                    if !relative_path(&anchor.path)
                        || anchor.anchor.trim().is_empty()
                        || anchor.anchor.len() > ANCHOR_MAX_BYTES
                        || anchor.line == Some(0)
                    {
                        problems.push(problem(format!(
                            "improvement {index}: anchor {:?} needs a relative path, a nonempty anchor and a positive line",
                            anchor.path
                        )));
                    }
                }
                if finding.evidence.len() > MAX_EVIDENCE {
                    problems.push(problem(format!(
                        "improvement {index}: at most {MAX_EVIDENCE} evidence entries"
                    )));
                }
                for evidence in &finding.evidence {
                    if evidence.source.len() > TEXT_MAX_BYTES
                        || evidence.note.len() > TEXT_MAX_BYTES
                    {
                        problems.push(problem(format!(
                            "improvement {index}: evidence is above {TEXT_MAX_BYTES} bytes"
                        )));
                    }
                }
                match (finding.reraises, &finding.new_evidence) {
                    (Some(number), evidence) => {
                        if section
                            .snapshot
                            .as_ref()
                            .and_then(|s| s.closed_issue(&finding.repository, number))
                            .is_none()
                        {
                            problems.push(problem(format!(
                                "improvement {index}: reraises {}#{number}, which is not a closed issue of the snapshot",
                                finding.repository
                            )));
                        }
                        text_problem(
                            &mut problems,
                            index,
                            "new_evidence",
                            evidence.as_deref().unwrap_or_default(),
                        );
                    }
                    (None, Some(_)) => problems.push(problem(format!(
                        "improvement {index}: new_evidence of a new entry needs reraises"
                    ))),
                    (None, None) => {}
                }
            }
            Finding::Covered(finding) => {
                let snapshot = section.snapshot.as_ref();
                if snapshot.is_some_and(|s| s.contains(&finding.repository, finding.issue)) {
                } else if snapshot
                    .and_then(|s| s.closed_issue(&finding.repository, finding.issue))
                    .is_some()
                {
                    problems.push(problem(format!(
                        "improvement {index}: issue {}#{} is closed; covered names open issues only",
                        finding.repository, finding.issue
                    )));
                } else {
                    problems.push(problem(format!(
                        "improvement {index}: issue {}#{} is not in the snapshot",
                        finding.repository, finding.issue
                    )));
                }
                if let Some(evidence) = &finding.new_evidence {
                    text_problem(&mut problems, index, "new_evidence", evidence);
                }
            }
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::result::EvidenceKind;

    fn section() -> JobImprovements {
        JobImprovements {
            level: ImprovementLevel::Important,
            instructions: String::new(),
            max_issues: 2,
            repositories: vec!["app".into()],
            snapshot: Some(IssueSnapshot {
                repositories: vec![SnapshotRepository {
                    id: "app".into(),
                    issues: vec![SnapshotIssue {
                        number: 9,
                        title: "Replace a deprecated option".into(),
                        author: "artidezi-bot".into(),
                        opened_by_artidezi: true,
                        body: "…".into(),
                        body_truncated: false,
                        closed_at: None,
                    }],
                    omitted: 0,
                    closed: vec![SnapshotIssue {
                        number: 4,
                        title: "Drop the ignored legacy option".into(),
                        author: "ann".into(),
                        opened_by_artidezi: false,
                        body: "Not wanted.".into(),
                        body_truncated: false,
                        closed_at: Some(Timestamp::now()),
                    }],
                    closed_omitted: 0,
                }],
            }),
        }
    }

    fn document() -> &'static str {
        r#"{"schema_version": 1, "improvements": [
          {"kind": "new", "repository": "app", "title": "Drop the ignored legacy option",
           "what": "The option has no effect.", "why": "It misleads readers.",
           "where": [{"path": "config/settings.php", "anchor": "$legacyOption", "line": 57}],
           "suggested_fix": "Remove it.",
           "evidence": [{"kind": "release_notes", "source": "https://example.org/notes"}]},
          {"kind": "covered", "repository": "app", "issue": 9, "new_evidence": "Still present."}
        ]}"#
    }

    #[test]
    fn valid_document_passes() {
        let document = decode_improvements(document().as_bytes()).unwrap();
        assert_eq!(document.improvements.len(), 2);
        assert!(validate_improvements(&section(), &document).is_empty());
        let Finding::New(new) = &document.improvements[0] else {
            panic!("first entry is new");
        };
        assert_eq!(new.evidence[0].kind, EvidenceKind::ReleaseNotes);
        assert_eq!(new.locations[0].line, Some(57));
    }

    #[test]
    fn empty_document_passes() {
        let document =
            decode_improvements(br#"{"schema_version": 1, "improvements": []}"#).unwrap();
        assert!(validate_improvements(&section(), &document).is_empty());
    }

    #[test]
    fn unknown_fields_and_oversized_documents_are_refused() {
        assert!(
            decode_improvements(
                br#"{"schema_version": 1, "improvements": [{"kind": "covered", "repository": "app", "issue": 9, "extra": 1}]}"#
            )
            .is_err()
        );
        let big = vec![b' '; IMPROVEMENTS_MAX_BYTES as usize + 1];
        assert!(decode_improvements(&big).unwrap_err().0.contains("limit"));
    }

    #[test]
    fn limits_repositories_and_snapshot_are_enforced() {
        let mut document = decode_improvements(document().as_bytes()).unwrap();
        let mut narrow = section();
        narrow.max_issues = 1;
        assert!(
            validate_improvements(&narrow, &document)[0]
                .0
                .contains("limit")
        );

        let mut unsnapshotted = section();
        unsnapshotted.snapshot = None;
        assert!(
            validate_improvements(&unsnapshotted, &document)
                .iter()
                .any(|p| p.0.contains("not in the snapshot"))
        );

        if let Finding::New(new) = &mut document.improvements[0] {
            new.repository = "elsewhere".into();
            new.title = "x".repeat(TITLE_MAX_CHARS + 1);
            new.locations[0].path = "../outside".into();
            new.what = "w".repeat(TEXT_MAX_BYTES + 1);
        }
        let problems = validate_improvements(&section(), &document);
        for needle in ["may not receive issues", "title", "anchor", "what is above"] {
            assert!(
                problems.iter().any(|p| p.0.contains(needle)),
                "{needle}: {problems:?}"
            );
        }
    }

    #[test]
    fn job_sections_are_bounded() {
        let app = RepositoryId::from("app");
        let repositories = BTreeSet::from([&app]);
        assert!(validate_job_improvements(&section(), &repositories).is_empty());
        let mut wide = section();
        wide.max_issues = MAX_ISSUES_PER_REVIEW + 1;
        wide.repositories.push("missing".into());
        if let Some(snapshot) = &mut wide.snapshot {
            snapshot.repositories[0].issues[0].body = "b".repeat(SNAPSHOT_MAX_BODY_BYTES + 1);
        }
        assert_eq!(validate_job_improvements(&wide, &repositories).len(), 3);
        // Closed issues carry their closing time, open ones none.
        let mut mixed = section();
        if let Some(snapshot) = &mut mixed.snapshot {
            snapshot.repositories[0].issues[0].closed_at = Some(Timestamp::now());
            snapshot.repositories[0].closed[0].closed_at = None;
        }
        assert_eq!(validate_job_improvements(&mixed, &repositories).len(), 2);
    }

    fn reraising() -> ImprovementsDocument {
        decode_improvements(
            br#"{"schema_version": 1, "improvements": [
              {"kind": "new", "repository": "app", "title": "Drop the ignored legacy option",
               "what": "The option has no effect.", "why": "It now fails the build.",
               "where": [{"path": "config/settings.php", "anchor": "$legacyOption"}],
               "suggested_fix": "Remove it.", "reraises": 4,
               "new_evidence": "The new release refuses the option."}
            ]}"#,
        )
        .unwrap()
    }

    #[test]
    fn reraising_needs_a_closed_snapshot_issue_and_new_evidence() {
        assert!(validate_improvements(&section(), &reraising()).is_empty());
        let problems = |edit: &dyn Fn(&mut NewFinding)| {
            let mut document = reraising();
            let Finding::New(new) = &mut document.improvements[0] else {
                panic!("new entry");
            };
            edit(new);
            validate_improvements(&section(), &document)
                .into_iter()
                .map(|p| p.0)
                .collect::<Vec<_>>()
        };
        for (edit, needle) in [
            (
                &(|new: &mut NewFinding| new.new_evidence = None) as &dyn Fn(&mut NewFinding),
                "new_evidence must not be empty",
            ),
            (
                &|new| new.new_evidence = Some(" ".into()),
                "new_evidence must not be empty",
            ),
            (
                &|new| new.new_evidence = Some("e".repeat(TEXT_MAX_BYTES + 1)),
                "new_evidence is above",
            ),
            // An open issue, or one the snapshot does not list, cannot be raised again.
            (&|new| new.reraises = Some(9), "not a closed issue"),
            (&|new| new.reraises = Some(5), "not a closed issue"),
            (&|new| new.reraises = None, "needs reraises"),
        ] {
            let problems = problems(edit);
            assert!(
                problems.iter().any(|p| p.contains(needle)),
                "{needle}: {problems:?}"
            );
        }
    }

    #[test]
    fn covered_names_open_snapshot_issues_only() {
        let document = decode_improvements(
            br#"{"schema_version": 1, "improvements": [
              {"kind": "covered", "repository": "app", "issue": 4}
            ]}"#,
        )
        .unwrap();
        let problems = validate_improvements(&section(), &document);
        assert!(
            problems[0]
                .0
                .contains("is closed; covered names open issues only"),
            "{problems:?}"
        );
    }
}
