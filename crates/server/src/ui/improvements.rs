// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
// SPDX-License-Identifier: Apache-2.0

//! Improvement issues and their fixes: the Improvements panel of assessing tasks, the origin of
//! fix tasks and event labels for a task's activity.

use super::*;
use artidezi_orchestrator::improvement_view::{self, Badge, Part, Reason, RowView, Standings};
use artidezi_orchestrator::state::StateAccess;
use std::collections::{BTreeMap, BTreeSet};

/// A row of an assessing task's Improvements panel.
pub(in super::super) struct PanelRow {
    pub view: RowView,
    /// The issue's forge page, built from configuration.
    pub issue_link: Option<String>,
    /// What a dry run would have opened: title and Markdown body.
    pub preview: Option<(String, String)>,
}

/// An assessing task's improvements: its rows, or why it has none.
pub(in super::super) struct TaskImprovements {
    /// The level the task's policy asked for, such as `important`.
    pub level: Option<String>,
    pub rows: Vec<PanelRow>,
    /// Why findings are missing, for each attempt that has a reason; trusted controller text.
    pub notices: Vec<String>,
}

/// The issue a fix task fixes, and the assessment that found it.
pub(in super::super) struct FixOrigin {
    pub row: ImprovementIssue,
    pub issue_link: Option<String>,
    pub assessment_number: Option<i64>,
}

fn issue_link(config: &Config, row: &ImprovementIssue, number: u64) -> Option<String> {
    match config.forges.get(&row.forge) {
        Some(forge) => Some(forge.thread_web_url(&row.remote, number, false)),
        None => row
            .issue_url
            .clone()
            .filter(|url| url.starts_with("https://") || url.starts_with("http://")),
    }
}

/// Loads the Improvements panel of an assessment, `None` when it has nothing to show.
pub(in super::super) fn task_improvements(
    o: &StateAccess,
    task: &Task,
    attempts: &[(String, u32)],
    events: &[Event],
) -> Result<Option<TaskImprovements>, ApiError> {
    if task.kind != TaskKind::PullRequest {
        return Ok(None);
    }
    let policy: Option<artidezi_config::ResolvedProjectPolicy> =
        serde_json::from_str(&task.policy_snapshot).ok();
    let level = policy
        .as_ref()
        .and_then(|policy| policy.improvements.as_ref())
        .and_then(|improvements| serde_json::to_value(improvements.level).ok())
        .and_then(|level| level.as_str().map(str::to_owned));
    let rows = o.db.list_improvement_issues(&task.id)?;
    let findings = o.db.task_improvement_findings(&task.id)?;
    if level.is_none() && rows.is_empty() && findings.is_empty() {
        return Ok(None);
    }
    let number = |attempt: &str| {
        attempts
            .iter()
            .find(|(id, _)| id == attempt)
            .map(|(_, number)| *number)
    };
    let several = attempts.len() > 1;
    let of_attempt = |attempt: &str| match number(attempt) {
        Some(number) if several => format!(" (attempt {number})"),
        _ => String::new(),
    };
    let mut notices = Vec::new();
    for event in events
        .iter()
        .filter(|event| event.kind == "improvement.not_offered")
    {
        let attempt = event.attempt_id.as_deref().unwrap_or_default();
        notices.push(format!(
            "Not offered{}: {}",
            of_attempt(attempt),
            event.payload["reason"].as_str().unwrap_or("unknown reason")
        ));
    }
    for document in &findings {
        let attempt = of_attempt(&document.attempt_id);
        let reason = document.reason.as_deref().unwrap_or("no reason recorded");
        match document.state {
            FindingsState::Rejected => {
                notices.push(format!("Findings rejected{attempt}: {reason}"))
            }
            FindingsState::Missing => {
                notices.push(format!("Findings did not arrive{attempt}: {reason}"))
            }
            FindingsState::Ignored => notices.push(format!("Not reported{attempt}: {reason}")),
            FindingsState::Received | FindingsState::Pending => {
                notices.push(format!("Findings are being processed{attempt}"))
            }
            FindingsState::Processed
                if !rows.iter().any(|row| row.attempt_id == document.attempt_id) =>
            {
                notices.push(format!(
                    "None found{attempt} (level: {})",
                    level.as_deref().unwrap_or("unknown")
                ))
            }
            FindingsState::Processed => {}
        }
    }
    let mut standings = Standings::new(&o.db, &o.config).with_tasks([task.clone()]);
    let mut panel = Vec::with_capacity(rows.len());
    for row in &rows {
        let view = standings.view(row)?;
        let preview = (row.state == ImprovementIssueState::WouldOpen)
            .then(|| artidezi_orchestrator::improvement_issue_preview(o, row).ok())
            .flatten()
            .filter(|(_, body)| !body.is_empty());
        panel.push(PanelRow {
            issue_link: row
                .issue_number
                .or(row.covered_issue)
                .and_then(|number| issue_link(&o.config, row, number)),
            view,
            preview,
        });
    }
    if panel.is_empty() && notices.is_empty() {
        return Ok(None);
    }
    Ok(Some(TaskImprovements {
        level,
        rows: panel,
        notices,
    }))
}

/// Loads what a fix task fixes.
pub(in super::super) fn fix_origin(
    o: &StateAccess,
    task: &Task,
) -> Result<Option<FixOrigin>, ApiError> {
    if task.kind != TaskKind::Improvement {
        return Ok(None);
    }
    let Some(row) = o.db.fix_row_of(&task.id)?.or_else(|| {
        // An earlier fix task of a row tried again: the row names its newest fix task only.
        let policy: artidezi_config::ResolvedProjectPolicy =
            serde_json::from_str(&task.policy_snapshot).ok()?;
        let fix = policy.improvement_fix?;
        o.db.get_improvement_issue(&fix.finding_id).ok().flatten()
    }) else {
        return Ok(None);
    };
    let assessment_number = match o.db.get_task(&row.task_id) {
        Ok(assessment) => Some(assessment.number),
        Err(artidezi_store::StoreError::NotFound { .. }) => None,
        Err(error) => return Err(error.into()),
    };
    Ok(Some(FixOrigin {
        issue_link: row
            .issue_number
            .and_then(|number| issue_link(&o.config, &row, number)),
        row,
        assessment_number,
    }))
}

/// The status pill of a finding that never became an issue of its own.
fn state_pill(row: &ImprovementIssue) -> String {
    let symbol = match row.state {
        ImprovementIssueState::WouldOpen => "search",
        ImprovementIssueState::Covered => "check",
        _ => "minus",
    };
    format!(
        r#"<span class="status closed">{}{}</span>"#,
        icon(symbol),
        improvement_view::state_label(row)
    )
}

/// A link to a fix PR, as published changes show forge links.
fn pr_link(mr: &PublishedMergeRequest) -> String {
    let link = if mr.url.starts_with("https://") || mr.url.starts_with("http://") {
        mr.url.as_str()
    } else {
        "#"
    };
    format!(
        r#"<a class="text-link forge-link" href="{}" target="_blank" rel="noopener noreferrer">{}<span>Fix PR #{}</span>{}</a><span>{}</span>"#,
        e(link),
        icon("forge"),
        mr.number,
        icon("external"),
        mr.state.as_str()
    )
}

/// A reason with the tasks and forge pages it names linked.
fn reason_html(reason: &Reason) -> String {
    let mut html = String::from("<span>");
    for part in &reason.0 {
        match part {
            Part::Text(text) => html.push_str(&e(text)),
            Part::Task(text, number) => write!(
                html,
                r#"<a class="text-link" href="/tasks/{number}">{}</a>"#,
                e(text)
            )
            .unwrap(),
            Part::Url(text, link)
                if link.starts_with("https://") || link.starts_with("http://") =>
            {
                write!(
                    html,
                    r#"<a class="text-link" href="{}" target="_blank" rel="noopener noreferrer">{}</a>"#,
                    e(link),
                    e(text)
                )
                .unwrap()
            }
            Part::Url(text, _) => html.push_str(&e(text)),
        }
    }
    html.push_str("</span>");
    html
}

fn task_link(task: &Task) -> String {
    format!(
        r#"<a class="text-link" href="/tasks/{0}">Task #{0}</a>"#,
        task.number
    )
}

/// What a row's fix stands at, for the meta line under its title.
pub(in super::super) fn fix_line(view: &RowView) -> String {
    let row = &view.row;
    let pr = view
        .open_fix_pr()
        .or_else(|| {
            view.fix_prs
                .iter()
                .find(|mr| mr.state == MergeRequestState::Merged)
        })
        .or_else(|| view.fix_prs.first());
    let task = view.fix_task.as_ref().map(task_link).unwrap_or_default();
    let parts: Vec<String> = match (&view.badge, row.state) {
        (Badge::ReportOnly, _) => vec!["ArtiDezi does not change this repository".into()],
        (Badge::NeedsAttention(problem), _) => {
            let mut parts = vec![format!(
                r#"<span class="improvement-problem">{}</span>"#,
                e(&problem.reason)
            )];
            parts.extend(pr.map(pr_link));
            parts.push(task);
            parts
        }
        // The badge says where the fix stands.
        (Badge::FixReady | Badge::FixInProgress, _) => {
            let mut parts: Vec<String> = pr.map(pr_link).into_iter().collect();
            parts.push(task);
            parts
        }
        (Badge::Closed, _) => match pr {
            Some(mr) => vec![pr_link(mr), task],
            None => vec![],
        },
        (Badge::Waiting(reason), ImprovementIssueState::Open) => {
            let mut parts = vec![reason_html(reason)];
            parts.extend(pr.map(pr_link));
            parts.push(task);
            parts
        }
        (_, ImprovementIssueState::Pending) => {
            vec!["Opens once the assessment's verdict is delivered".into()]
        }
        (_, ImprovementIssueState::WouldOpen) => vec!["Dry run: nothing was opened".into()],
        (_, ImprovementIssueState::Covered) => {
            vec![format!(
                "Covered by #{}",
                row.covered_issue.unwrap_or_default()
            )]
        }
        _ => vec![],
    };
    parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(r#"<span aria-hidden="true">·</span>"#)
}

/// A row's heading, as incoming changes show theirs: repository, issue number and title, the
/// number and title linked to the forge when known.
fn heading(row: &ImprovementIssue, link: Option<&str>) -> String {
    let title = row
        .title
        .as_deref()
        .map(|title| e(&short(title, 220)))
        .unwrap_or_else(|| match row.covered_issue {
            Some(number) => format!("Already covered by #{number}"),
            None => "Untitled finding".into(),
        });
    let number = row.issue_number.or(row.covered_issue);
    let reference = match (number, link) {
        (Some(number), Some(link)) => format!(
            r#"<a class="source-number" href="{0}" target="_blank" rel="noopener noreferrer">#{number}</a> <span class="source-title-group">(<a class="source-title" href="{0}" target="_blank" rel="noopener noreferrer">{title}</a>)</span>"#,
            e(link)
        ),
        (Some(number), None) => format!(
            r#"<span class="source-number">#{number}</span> <span class="source-title-group">(<span class="source-title">{title}</span>)</span>"#
        ),
        (None, _) => format!(
            r#"<span class="source-title-group">(<span class="source-title">{title}</span>)</span>"#
        ),
    };
    format!(
        r#"<h3 class="source-heading"><span class="source-repository">{}<span>{}</span></span> {reference}</h3>"#,
        icon("forge-issue"),
        e(&row.remote)
    )
}

/// Issue text as the controller renders it, for display: the collapsed evidence block becomes a
/// heading and the marker is left out, since the page shows Markdown with inert HTML.
fn preview_markdown(body: &str) -> String {
    body.lines()
        .filter(|line| {
            !matches!(line.trim(), "<details>" | "</details>")
                && !line.trim_start().starts_with("<!-- artidezi:")
        })
        .map(|line| {
            match line
                .trim()
                .strip_prefix("<summary>")
                .and_then(|rest| rest.strip_suffix("</summary>"))
            {
                Some(summary) => format!("**{summary}**"),
                None => line.to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The Improvements panel of an assessing task.
impl TaskImprovements {
    /// Whether a row can still change without anyone acting on this page: its verdict waits for
    /// delivery, its issue is open, or a fix PR is still open. A finished assessment's page keeps
    /// refreshing while one can.
    pub(in super::super) fn changing(&self) -> bool {
        self.rows.iter().any(|row| {
            matches!(
                row.view.row.state,
                ImprovementIssueState::Pending | ImprovementIssueState::Open
            ) || row.view.open_fix_pr().is_some()
        })
    }
}

pub(in super::super) fn panel(improvements: &TaskImprovements) -> String {
    let mut body = format!(
        r#"<section class="panel improvements-panel" id="improvements"><header class="card-header"><h2>Improvements</h2>{}</header>"#,
        improvements.level.as_deref().map_or_else(String::new, |level| format!(
            r#"<span class="badge" title="The level the project asks assessments for">Level: {}</span>"#,
            e(level)
        ))
    );
    for notice in &improvements.notices {
        write!(body, r#"<p class="improvement-notice">{}</p>"#, e(notice)).unwrap();
    }
    if !improvements.rows.is_empty() {
        body.push_str(r#"<div class="improvement-list">"#);
    }
    for row in &improvements.rows {
        let line = fix_line(&row.view);
        write!(
            body,
            r#"<div class="improvement-row" id="finding-{}"><div class="improvement-main">{}{}"#,
            e(&row.view.row.finding_id),
            heading(&row.view.row, row.issue_link.as_deref()),
            if line.is_empty() {
                String::new()
            } else {
                format!(r#"<div class="task-meta source-meta">{line}</div>"#)
            }
        )
        .unwrap();
        if let Some((title, markdown_body)) = &row.preview {
            write!(
                body,
                r#"<details class="improvement-preview"><summary>{}</summary><div class="markdown">{}{}</div></details>"#,
                if title.is_empty() {
                    "Show the comment it would post"
                } else {
                    "Show the issue it would open"
                },
                if title.is_empty() {
                    String::new()
                } else {
                    format!("<h3>{}</h3>", e(title))
                },
                markdown::render(&preview_markdown(markdown_body))
            )
            .unwrap();
        }
        write!(body, "</div>{}</div>", badge_pill(&row.view)).unwrap();
    }
    if !improvements.rows.is_empty() {
        body.push_str("</div>");
    }
    body.push_str("</section>");
    body
}

/// The fix task's origin: the issue it fixes and the assessment that found it.
pub(in super::super) fn origin_row(origin: &FixOrigin) -> String {
    let number = origin.row.issue_number.unwrap_or_default();
    let issue = match &origin.issue_link {
        Some(link) => format!(
            r#"<a class="text-link forge-link" href="{}" target="_blank" rel="noopener noreferrer">{}<span>Fixes {} #{number}</span>{}</a>"#,
            e(link),
            icon("forge-issue"),
            e(&origin.row.remote),
            icon("external")
        ),
        None => format!("<span>Fixes {} #{number}</span>", e(&origin.row.remote)),
    };
    let found = origin.assessment_number.map_or_else(String::new, |task| {
        format!(
            r##"<a class="text-link" href="/tasks/{task}#finding-{}">Found in Task #{task}</a>"##,
            e(&origin.row.finding_id)
        )
    });
    format!(r#"<div class="source-row fix-origin">{issue}{found}</div>"#)
}

/// Where a row's fix stands: its tone, icon, label and explanation. An ended issue shows how it
/// ended, such as Fixed.
fn standing(view: &RowView) -> (&'static str, &'static str, &'static str, String) {
    match &view.badge {
        Badge::Waiting(reason) => ("closed", "clock", "Waiting", reason.text()),
        Badge::FixInProgress => (
            "working",
            "clock",
            "Fix in progress",
            "A fix task is working on it".into(),
        ),
        Badge::FixReady => (
            "awaiting_review",
            "eye",
            "Fix ready for review",
            "A fix PR waits for review".into(),
        ),
        Badge::NeedsAttention(problem) => (
            "needs_human",
            "alert",
            "Needs attention",
            problem.reason.clone(),
        ),
        Badge::ReportOnly => (
            "report_only",
            "forge-issue",
            "Report only",
            "The issue is in a repository ArtiDezi does not change".into(),
        ),
        Badge::Closed if view.row.fixed => (
            "done",
            "check",
            improvement_view::state_label(&view.row),
            "A fix PR was merged".into(),
        ),
        Badge::Closed => (
            "closed",
            "closed",
            improvement_view::state_label(&view.row),
            "The issue ended without a merged fix".into(),
        ),
    }
}

/// The status pill of a row: where its fix stands, or for findings that never became an issue
/// of their own, what happened to them.
pub(in super::super) fn badge_pill(view: &RowView) -> String {
    if matches!(
        view.row.state,
        ImprovementIssueState::WouldOpen
            | ImprovementIssueState::Covered
            | ImprovementIssueState::DuplicateTitle
            | ImprovementIssueState::ClosedTitle
            | ImprovementIssueState::Superseded
    ) {
        return state_pill(&view.row);
    }
    let (tone, symbol, label, title) = standing(view);
    format!(
        r#"<span class="status {tone}" title="{}">{}{label}</span>"#,
        e(&title),
        icon(symbol)
    )
}

/// A row of the Improvements page: an issue ArtiDezi opened.
pub(in super::super) struct PageRow {
    pub view: RowView,
    pub issue_link: Option<String>,
    pub assessment_number: Option<i64>,
}

/// Whether a row's issue is open, as the page's tabs split them.
fn is_open(row: &ImprovementIssue) -> bool {
    row.state == ImprovementIssueState::Open
}

/// Loads the issues ArtiDezi opened in projects the user may read, newest first. Only
/// ArtiDezi's records are read; the page makes no forge request.
pub(in super::super) fn page_rows(
    o: &StateAccess,
    access: &Access,
) -> Result<(Vec<PageRow>, Vec<String>), ApiError> {
    let rows: Vec<_> =
        o.db.all_improvement_issues()?
            .into_iter()
            .filter(|row| row.issue_number.is_some() && access.can_read(&row.project))
            .collect();
    let mut projects: Vec<String> = o
        .config
        .projects
        .iter()
        .filter(|(name, project)| project.improvements.is_some() && access.can_read(name))
        .map(|(name, _)| name.clone())
        .chain(rows.iter().map(|row| row.project.clone()))
        .collect();
    projects.sort();
    projects.dedup();
    let mut standings = Standings::new(&o.db, &o.config).with_tasks(o.db.list_tasks(None)?);
    let mut page = Vec::with_capacity(rows.len());
    for row in rows {
        let view = standings.view(&row)?;
        let assessment_number = match o.db.get_task(&row.task_id) {
            Ok(task) => Some(task.number),
            Err(artidezi_store::StoreError::NotFound { .. }) => None,
            Err(error) => return Err(error.into()),
        };
        page.push(PageRow {
            issue_link: issue_link(&o.config, &row, row.issue_number.unwrap_or_default()),
            view,
            assessment_number,
        });
    }
    Ok((page, projects))
}

pub(in super::super) fn improvements_url(query: &TaskQuery) -> String {
    format!(
        "/improvements?project={}&filter={}&q={}&page={}",
        url(&query.project),
        url(&query.filter),
        url(&query.q),
        query.page.max(1)
    )
}

fn scope_fields(query: &TaskQuery) -> String {
    format!(
        r#"<input type="hidden" name="project" value="{}"><input type="hidden" name="filter" value="{}"><input type="hidden" name="q" value="{}"><input type="hidden" name="page" value="{}">"#,
        e(&query.project),
        e(&query.filter),
        e(&query.q),
        query.page.max(1)
    )
}

fn matches(row: &ImprovementIssue, search: &str) -> bool {
    if search.is_empty() {
        return true;
    }
    let number = row.issue_number.unwrap_or_default();
    [
        row.remote.to_lowercase(),
        row.project.to_lowercase(),
        format!("#{number}"),
        format!("{} #{number}", row.remote.to_lowercase()),
        row.title.as_deref().unwrap_or_default().to_lowercase(),
    ]
    .iter()
    .any(|text| text.contains(search))
}

/// The Improvements page: the issues ArtiDezi opened and where their fixes stand.
pub(in super::super) fn improvements_page(
    rows: &[PageRow],
    projects: &[String],
    token: &Session,
    query: &TaskQuery,
    access: &Access,
) -> String {
    let mut body = search_form(
        "/improvements",
        "Search issues or repositories",
        query,
        Some(projects.iter().map(String::as_str).collect()),
    );
    body.push_str(r#"<section class="task-board" id="live-content" data-refresh="true"><div class="incoming-controls">"#);
    let search = query.q.trim().to_lowercase();
    let matching: Vec<_> = rows
        .iter()
        .filter(|row| {
            (query.project.is_empty() || query.project == row.view.row.project)
                && matches(&row.view.row, &search)
        })
        .collect();
    let filter = if query.filter == "closed" {
        "closed"
    } else {
        ""
    };
    let in_filter = |row: &&PageRow, filter: &str| is_open(&row.view.row) == filter.is_empty();
    write!(body, r#"<form id="task-filters" class="tabs" method="get" action="/improvements" aria-label="Filter improvement issues"><input type="hidden" name="q" value="{}"><input type="hidden" name="project" value="{}">"#, e(&query.q), e(&query.project)).unwrap();
    for (key, label, symbol, tone) in [
        ("", "Open", "eye", "open"),
        ("closed", "Closed", "closed", "closed"),
    ] {
        let count = matching.iter().filter(|row| in_filter(row, key)).count();
        write!(body, r#"<button type="submit" name="filter" value="{key}" class="filter-tab {}" aria-pressed="{}">{}{label}<span class="filter-count {} {tone}">{count}</span></button>"#, if filter == key { "active" } else { "" }, filter == key, icon(symbol), if count > 0 { "nonzero" } else { "" }).unwrap();
    }
    body.push_str("</form></div><div class=\"discovery-list\">");
    let filtered: Vec<_> = matching
        .into_iter()
        .filter(|row| in_filter(row, filter))
        .collect();
    const PAGE_SIZE: usize = 25;
    let pages = filtered.len().div_ceil(PAGE_SIZE).max(1);
    let page = query.page.clamp(1, pages);
    if filtered.is_empty() {
        write!(
            body,
            r#"<div class="empty-state"><h2>No matching issues</h2><p>{}</p></div>"#,
            if projects.is_empty() {
                "No project reports improvements. Configure a project's improvements to have assessments open issues."
            } else {
                "Issues ArtiDezi opens for improvements its assessments find appear here."
            }
        )
        .unwrap();
    }
    for row in filtered.iter().skip((page - 1) * PAGE_SIZE).take(PAGE_SIZE) {
        let issue = &row.view.row;
        let (tone, ..) = standing(&row.view);
        let found = row.assessment_number.map_or_else(String::new, |task| {
            format!(
                r##"<a class="text-link" href="/tasks/{task}#finding-{}">Found in Task #{task}</a>"##,
                e(&issue.finding_id)
            )
        });
        let line = fix_line(&row.view);
        write!(
            body,
            r#"<article class="task-row discovery-source improvement-issue row-tone-{tone}" id="finding-{}"><div class="task-row-main source-main">{}<div class="task-meta source-meta"><a class="source-project text-link" href="/improvements?project={}" title="Project">{}{}</a>{found}</div>{}</div><div class="task-row-end source-end"><div class="source-actions">"#,
            e(&issue.finding_id),
            heading(issue, row.issue_link.as_deref()),
            url(&issue.project),
            icon("project"),
            e(&issue.project),
            if line.is_empty() {
                String::new()
            } else {
                format!(r#"<div class="task-meta source-meta improvement-fix">{line}</div>"#)
            }
        )
        .unwrap();
        if let Badge::NeedsAttention(problem) = &row.view.badge
            && problem.try_again
            && access.can_write(&issue.project)
        {
            write!(
                body,
                r#"<form method="post" action="/improvements/{}/try-again">{}{}<button class="button positive" title="Queues a new fix task for this issue; it joins the next batch">{}Try again</button></form>"#,
                url(&issue.finding_id),
                csrf(token),
                scope_fields(query),
                icon("play")
            )
            .unwrap();
        }
        write!(body, "</div>{}</div></article>", badge_pill(&row.view)).unwrap();
    }
    body.push_str("</div>");
    if pages > 1 {
        write!(body, r#"<nav class="pagination" aria-label="Improvement issue pages"><span>Page {page} of {pages} · {} issues</span><div>"#, filtered.len()).unwrap();
        for (number, label, rel) in [
            (page.saturating_sub(1), "Previous", "prev"),
            (page + 1, "Next", "next"),
        ] {
            if number > 0 && number <= pages {
                write!(body, r#"<a class="button secondary" rel="{rel}" href="/improvements?project={}&amp;filter={}&amp;q={}&amp;page={number}">{label}</a>"#, url(&query.project), url(filter), url(&query.q)).unwrap();
            }
        }
        body.push_str("</div></nav>");
    }
    body.push_str("</section>");
    root_shell("Improvements", token, "improvements", "", &body)
}

/// The issue an event names, as `#N`, when it names one.
fn issue_ref(event: &Event) -> String {
    event.payload["issue"]
        .as_u64()
        .or_else(|| event.payload["number"].as_u64())
        .map_or_else(String::new, |number| format!(" #{number}"))
}

impl TaskImprovements {
    /// How the Activity names the issue of each row, by finding ID: `#N`, with the repository when
    /// the rows span several. Rows without an issue are left out.
    pub(in super::super) fn event_issues(&self) -> BTreeMap<String, String> {
        let remotes: BTreeSet<_> = self
            .rows
            .iter()
            .map(|row| row.view.row.remote.to_lowercase())
            .collect();
        self.rows
            .iter()
            .filter_map(|row| {
                let row = &row.view.row;
                let number = row.issue_number.or(row.covered_issue)?;
                let reference = if remotes.len() > 1 {
                    format!("{}#{number}", row.remote)
                } else {
                    format!("#{number}")
                };
                Some((row.finding_id.clone(), reference))
            })
            .collect()
    }
}

/// The activity label and tone of an improvement or fix event; `None` for other events. `issue`
/// names the issue of the row the event is about, when the event belongs to one, as
/// [`TaskImprovements::event_issues`] does.
pub(in super::super) fn event_label(
    event: &Event,
    issue: Option<&str>,
) -> Option<(String, &'static str)> {
    // The PR or issue number the event itself records.
    let number = issue_ref(event);
    // The row's issue: what the event records, unless the row names it.
    let issue_or_number = issue.map_or_else(|| number.clone(), |issue| format!(" {issue}"));
    let of = issue.map_or_else(String::new, |issue| format!(" for {issue}"));
    let (label, tone) = match event.kind.as_str() {
        "improvement.not_offered" => ("Improvement findings not offered".to_owned(), "neutral"),
        "improvement.findings_received" => ("Improvement findings received".into(), "neutral"),
        "improvement.findings_missing" => {
            ("Improvement findings did not arrive".into(), "attention")
        }
        "improvement.findings_processed" => {
            let count = event.payload["findings"].as_u64().unwrap_or(0);
            (
                format!(
                    "{count} improvement finding{} recorded",
                    if count == 1 { "" } else { "s" }
                ),
                "success",
            )
        }
        "improvement.findings_rejected" => ("Improvement findings rejected".into(), "attention"),
        "improvement.findings_ignored" => (
            "Improvement findings ignored for this outcome".into(),
            "neutral",
        ),
        "improvement.issue_planned" => (format!("Improvement issue prepared{of}"), "neutral"),
        "improvement.issue_opened" => (
            format!("Improvement issue{issue_or_number} opened"),
            "success",
        ),
        "improvement.covered" => (
            format!("Finding already covered by{issue_or_number}"),
            "neutral",
        ),
        "improvement.comment_planned" => (format!("Evidence comment prepared{of}"), "neutral"),
        "improvement.comment_posted" => {
            (format!("New evidence added to{issue_or_number}"), "success")
        }
        "improvement.duplicate_title" => (
            format!("Finding skipped: open issue{number} has the same title"),
            "neutral",
        ),
        "improvement.closed_title" => (
            format!("Finding not raised again: closed issue{number} has the same title"),
            "neutral",
        ),
        "improvement.superseded" if event.payload["delivery"] == "unconfirmed" => (
            "Findings dropped: the verdict's delivery could not be confirmed".into(),
            "neutral",
        ),
        "improvement.superseded" => (
            "Findings dropped: the assessment was retired before its verdict".into(),
            "neutral",
        ),
        "improvement.write_refused" => (format!("Improvement write refused{of}"), "attention"),
        "improvement.issue_failed" => ("Opening an improvement issue failed".into(), "attention"),
        "improvement.issue_conflict" | "improvement.comment_conflict" => (
            format!("A finding's marker is on an unexpected forge item{of}"),
            "attention",
        ),
        "improvement.retry_scheduled" => (
            "Improvement issue retry scheduled after a temporary failure".into(),
            "progress",
        ),
        "improvement.delivery_observed" => {
            ("Verdict delivery confirmed on the forge".into(), "neutral")
        }
        "improvement.delivery_settled" if event.payload["gate"] == "not_landed" => (
            "Change closed without landing; fixes queued".into(),
            "neutral",
        ),
        "improvement.delivery_settled" => ("Change landed; fixes queued".into(), "success"),
        "improvement.issue_closed" => (
            format!("Improvement issue{issue_or_number} closed"),
            "neutral",
        ),
        "improvement.issue_unlabelled" => (
            format!("Improvement issue{issue_or_number} lost its label"),
            "neutral",
        ),
        "improvement.issue_gone" => (
            format!("Improvement issue{issue_or_number} was deleted"),
            "neutral",
        ),
        "improvement.fix_left_open" => (
            format!("Fix PR{number}{of} left open: someone else changed it"),
            "attention",
        ),
        "fix.admitted" => (format!("Fix task started{of}"), "progress"),
        "fix.retry_requested" => (format!("Fix requested again{of}"), "progress"),
        "fix.merged" => (format!("Fix PR{of} merged"), "success"),
        "fix.declined" => (
            format!("Fix PR{number}{of} closed without merging"),
            "attention",
        ),
        "fix.no_longer_applies" => (format!("Fix{of} no longer applies"), "neutral"),
        "fix.issue_comment_planned" => (format!("Issue comment prepared{of}"), "neutral"),
        "fix.issue_commented" => (format!("Commented on issue{issue_or_number}"), "neutral"),
        "fix.issue_close_planned" => (format!("Issue close prepared{of}"), "neutral"),
        "fix.issue_close_failed" if issue_or_number.is_empty() => {
            ("Closing the issue failed".into(), "attention")
        }
        "fix.issue_close_failed" => (
            format!("Closing issue{issue_or_number} failed"),
            "attention",
        ),
        "fix.issue_close_refused" if issue_or_number.is_empty() => {
            ("Closing the issue was refused".into(), "attention")
        }
        "fix.issue_close_refused" => (
            format!("Closing issue{issue_or_number} was refused"),
            "attention",
        ),
        "fix.close_planned" => ("Fix PR close prepared".into(), "neutral"),
        "fix.close_conflict" => (
            format!("Fix PR{number} left open: someone else changed it"),
            "attention",
        ),
        "fix.conflict_revision" => (
            "Fix revised after a conflict with its target".into(),
            "progress",
        ),
        "fix.verification_revision" => (
            "Fix revised after its verification failed".into(),
            "progress",
        ),
        "fix.needs_attention" => (format!("Fix PR{number} waits for a person"), "attention"),
        "fix.publication_recovered" => ("Fix PR publication checked".into(), "neutral"),
        "fix.retired" => ("Fix retired: its issue ended".into(), "neutral"),
        _ => return None,
    };
    Some((label, tone))
}

/// An Activity label as HTML, its row's issue linked to the row in the Improvements panel and
/// the rest to the event's details.
pub(in super::super) fn event_label_html(
    label: &str,
    issue: Option<(&str, &str)>,
    details: &str,
) -> String {
    let details_link = |text: &str| {
        format!(
            r#"<a class="event-link" href="{}" title="View event details">{}</a>"#,
            e(details),
            e(text)
        )
    };
    // The issue, where no digit continues it: `#1` is not in `#12`.
    let found = issue.and_then(|(reference, finding)| {
        label.match_indices(reference).find_map(|(at, _)| {
            let after = &label[at + reference.len()..];
            (!after.starts_with(|c: char| c.is_ascii_digit())).then_some((at, reference, finding))
        })
    });
    let Some((at, reference, finding)) = found else {
        return format!(
            r#"<a class="event-link" href="{}" title="View event details"><strong>{}</strong></a>"#,
            e(details),
            e(label)
        );
    };
    let (before, after) = (&label[..at], &label[at + reference.len()..]);
    format!(
        r##"<strong>{}{}<a class="text-link" href="#finding-{}">{}</a>{}</strong>"##,
        details_link(before.trim_end()),
        if before.ends_with(' ') { " " } else { "" },
        e(finding),
        e(reference),
        e(after)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: &str, payload: serde_json::Value) -> Event {
        Event {
            id: 1,
            at: Timestamp::now(),
            task_id: None,
            attempt_id: None,
            actor: "orchestrator".into(),
            kind: kind.into(),
            payload,
        }
    }

    #[test]
    fn improvement_and_fix_events_have_labels() {
        let label = |kind: &str, payload| event_label(&event(kind, payload), None).unwrap();
        assert_eq!(
            label(
                "improvement.issue_opened",
                serde_json::json!({"number": 12})
            ),
            ("Improvement issue #12 opened".into(), "success")
        );
        assert_eq!(
            label(
                "improvement.findings_processed",
                serde_json::json!({"findings": 1})
            )
            .0,
            "1 improvement finding recorded"
        );
        assert_eq!(
            label("fix.declined", serde_json::json!({"number": 45})),
            ("Fix PR #45 closed without merging".into(), "attention")
        );
        assert_eq!(
            label(
                "improvement.delivery_settled",
                serde_json::json!({"gate": "not_landed"})
            )
            .0,
            "Change closed without landing; fixes queued"
        );
        assert_eq!(
            label(
                "improvement.closed_title",
                serde_json::json!({"number": 80})
            ),
            (
                "Finding not raised again: closed issue #80 has the same title".into(),
                "neutral"
            )
        );
        assert!(event_label(&event("task.created", serde_json::json!({})), None).is_none());
    }

    #[test]
    fn events_of_a_row_name_its_issue() {
        let label =
            |kind: &str, payload| event_label(&event(kind, payload), Some("#16")).unwrap().0;
        let finding = serde_json::json!({"finding_id": "att:0"});
        assert_eq!(
            label("fix.admitted", finding.clone()),
            "Fix task started for #16"
        );
        assert_eq!(
            label("fix.retry_requested", finding.clone()),
            "Fix requested again for #16"
        );
        assert_eq!(
            label("fix.merged", finding.clone()),
            "Fix PR for #16 merged"
        );
        assert_eq!(
            label("fix.declined", serde_json::json!({"number": 45})),
            "Fix PR #45 for #16 closed without merging"
        );
        assert_eq!(
            label(
                "improvement.fix_left_open",
                serde_json::json!({"number": 45})
            ),
            "Fix PR #45 for #16 left open: someone else changed it"
        );
        assert_eq!(
            label("fix.no_longer_applies", finding.clone()),
            "Fix for #16 no longer applies"
        );
        assert_eq!(
            label("fix.issue_close_failed", serde_json::json!({"issue": 16})),
            "Closing issue #16 failed"
        );
        assert_eq!(
            label(
                "improvement.issue_opened",
                serde_json::json!({"number": 16})
            ),
            "Improvement issue #16 opened"
        );
        // Without a row, the event's own number, or nothing.
        assert_eq!(
            event_label(
                &event("fix.issue_close_failed", serde_json::json!({})),
                None
            )
            .unwrap()
            .0,
            "Closing the issue failed"
        );
        assert_eq!(
            event_label(&event("fix.admitted", finding), None)
                .unwrap()
                .0,
            "Fix task started"
        );
    }

    #[test]
    fn activity_links_the_issue_to_its_row() {
        assert_eq!(
            event_label_html(
                "Fix PR #45 for #1 closed without merging",
                Some(("#1", "att:0")),
                "/tasks/3/events/9"
            ),
            r##"<strong><a class="event-link" href="/tasks/3/events/9" title="View event details">Fix PR #45 for</a> <a class="text-link" href="#finding-att:0">#1</a> closed without merging</strong>"##
        );
        // `#1` is not in `#12`.
        assert_eq!(
            event_label_html(
                "Improvement issue #12 opened",
                Some(("#1", "att:0")),
                "/tasks/3/events/9"
            ),
            r#"<a class="event-link" href="/tasks/3/events/9" title="View event details"><strong>Improvement issue #12 opened</strong></a>"#
        );
    }
}
