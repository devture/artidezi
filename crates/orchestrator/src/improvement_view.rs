// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Where each improvement issue row stands for people: the badge of the Improvements page, the
//! fix column of a task's Improvements panel and the row's attention items. Derived from stored
//! state only (the row, the events about it, its fix task and that task's PRs), never from the
//! forge, so the pages and the attention projection agree.

use std::collections::BTreeMap;

use artidezi_config::Config;
use artidezi_contract::time::{SignedDuration, Timestamp};
use artidezi_store::Db;
use artidezi_store::model::*;

use crate::Result;

/// The badge of a row on the Improvements page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Badge {
    /// For its change to land, a free slot or an earlier batch; the reason is shown.
    Waiting(Reason),
    /// A fix task is working on it.
    FixInProgress,
    /// A fix PR is open and waits for review.
    FixReady,
    /// Something only a person can resolve; why.
    NeedsAttention(Problem),
    /// The issue is in a repository ArtiDezi does not change.
    ReportOnly,
    /// The issue ended, fixed or not.
    Closed,
}

impl Badge {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Waiting(_) => "Waiting",
            Self::FixInProgress => "Fix in progress",
            Self::FixReady => "Fix ready for review",
            Self::NeedsAttention(_) => "Needs attention",
            Self::ReportOnly => "Report only",
            Self::Closed => "Closed",
        }
    }
}

/// A reason shown on a page, in parts that may link to what they name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reason(pub Vec<Part>);

/// A part of a [`Reason`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Part {
    Text(String),
    /// Text that links to a task.
    Task(String, i64),
    /// Text that links to a forge page.
    Url(String, String),
}

impl Reason {
    /// The reason as plain text.
    pub fn text(&self) -> String {
        self.0
            .iter()
            .map(|part| match part {
                Part::Text(text) | Part::Task(text, _) | Part::Url(text, _) => text.as_str(),
            })
            .collect()
    }
}

impl From<&str> for Reason {
    fn from(text: &str) -> Self {
        Self(vec![Part::Text(text.into())])
    }
}

impl From<String> for Reason {
    fn from(text: String) -> Self {
        Self(vec![Part::Text(text)])
    }
}

/// Why a row needs a person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub reason: String,
    /// When it began, for attention episodes.
    pub since: Timestamp,
    /// The fix task carries the problem as an attention item of its own (`task:<id>`), so the
    /// row's item leaves it out.
    pub on_fix_task: bool,
    /// **Try again** resolves it.
    pub try_again: bool,
}

/// Everything stored about one row that its standing depends on.
pub struct RowFacts<'a> {
    pub row: &'a ImprovementIssue,
    /// Events of the assessing task about this row, oldest first.
    pub events: Vec<&'a Event>,
    pub fix_task: Option<&'a Task>,
    /// The current fix task's PRs.
    pub fix_prs: &'a [PublishedMergeRequest],
    /// The current fix task's events, oldest first.
    pub fix_events: &'a [Event],
    /// Why the issue is no longer the one ArtiDezi opened, from the reporter's last read.
    pub foreign: Option<&'a str>,
    /// The source change's reference, such as `#6` or `org/app#6`, for "Waiting for #6 to land".
    pub source: Option<String>,
    /// Where the row stands in its project's admission queue.
    pub queue: QueuePosition,
    /// What holds its project's fix slots, in [`artidezi_store::Db::fix_slot_holders`] order;
    /// admission counts the same rows.
    pub slot_holders: &'a [SlotHolder],
}

/// A waiting row's place in its project's admission queue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueuePosition {
    /// Its batch is the oldest waiting one.
    pub first_batch: bool,
    /// The rows of its batch.
    pub batch_rows: u32,
    /// `max_open_fix_prs`, when the project still has improvements.
    pub slots: Option<u32>,
}

/// A row whose fix holds one of its project's fix slots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotHolder {
    pub remote: String,
    pub issue_number: Option<u64>,
    /// Its fix task's number, when the task still exists.
    pub task_number: Option<i64>,
    pub hold: Hold,
}

/// Why a fix holds its slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hold {
    /// Its fix task needs a person, and has an open fix PR or a result to publish.
    NeedsPerson,
    /// Its fix PR is open, and its URL.
    OpenPr(u64, String),
    /// Its fix task is working or waiting.
    InProgress,
    /// Its fix PR's publication is not settled yet.
    Publishing,
}

impl SlotHolder {
    /// What holds a slot, from the row, its fix task and that task's PRs: the reasons
    /// [`artidezi_store::Db::fix_slot_holders`] counts it for.
    pub fn new(row: &ImprovementIssue, task: Option<&Task>, prs: &[PublishedMergeRequest]) -> Self {
        let open = prs.iter().find(|mr| mr.state == MergeRequestState::Open);
        let hold = match (task, open) {
            (Some(task), _) if task.state == TaskState::NeedsHuman => Hold::NeedsPerson,
            (_, Some(mr)) => Hold::OpenPr(mr.number, mr.url.clone()),
            (Some(task), None) if !task.state.is_terminal() => Hold::InProgress,
            _ => Hold::Publishing,
        };
        Self {
            remote: row.remote.clone(),
            issue_number: row.issue_number,
            task_number: task.map(|task| task.number),
            hold,
        }
    }

    /// Says what holds the slot, naming the issue as a row in `remote` refers to it.
    fn parts(&self, remote: &str) -> Vec<Part> {
        let issue = match self.issue_number {
            Some(number) if self.remote.eq_ignore_ascii_case(remote) => format!("#{number}"),
            Some(number) => format!("{}#{number}", self.remote),
            None => "another issue".into(),
        };
        let fix = |text: String| match self.task_number {
            Some(number) => Part::Task(text, number),
            None => Part::Text(text),
        };
        match &self.hold {
            Hold::OpenPr(number, url) => vec![
                Part::Url(format!("fix PR #{number}"), url.clone()),
                Part::Text(format!(" for {issue} is open")),
            ],
            Hold::NeedsPerson => vec![
                fix(format!("{issue}'s fix")),
                Part::Text(" needs a person".into()),
            ],
            Hold::InProgress => vec![
                fix(format!("{issue}'s fix")),
                Part::Text(" is in progress".into()),
            ],
            Hold::Publishing => vec![
                fix(format!("{issue}'s fix")),
                Part::Text(" PR is not confirmed yet".into()),
            ],
        }
    }
}

/// Why a row waits for a fix slot: what holds one, the fix that needs a person first.
fn slot_wait(remote: &str, holders: &[SlotHolder]) -> Reason {
    let first = holders
        .iter()
        .find(|holder| holder.hold == Hold::NeedsPerson)
        .or(holders.first());
    let mut parts = vec![Part::Text("Waiting for a fix slot".into())];
    if let Some(first) = first {
        parts.push(Part::Text(": ".into()));
        parts.extend(first.parts(remote));
    }
    if holders.len() > 1 {
        parts.push(Part::Text(format!(", and {} more", holders.len() - 1)));
    }
    Reason(parts)
}

fn reason(event: &Event) -> Option<String> {
    event.payload["reason"]
        .as_str()
        .map(str::to_owned)
        .filter(|reason| !reason.trim().is_empty())
}

/// A row's open fix PR, if its current fix task has one.
pub fn open_fix_pr<'a>(facts: &RowFacts<'a>) -> Option<&'a PublishedMergeRequest> {
    facts
        .fix_prs
        .iter()
        .find(|mr| mr.state == MergeRequestState::Open)
}

/// Why a row's issue could not be written, from the latest event that stopped it.
fn write_problem(facts: &RowFacts<'_>) -> Problem {
    let row = facts.row;
    let event = facts.events.iter().rev().find(|event| {
        matches!(
            event.kind.as_str(),
            "improvement.write_refused"
                | "improvement.issue_failed"
                | "improvement.issue_conflict"
                | "improvement.comment_conflict"
        )
    });
    let what = match row.state {
        ImprovementIssueState::Refused => "Current configuration no longer allows the write",
        ImprovementIssueState::Conflict => {
            "The finding's marker is on an issue that does not match"
        }
        _ => "The forge refused the write",
    };
    Problem {
        reason: match event.and_then(|event| reason(event)) {
            Some(reason) => format!("{what}: {reason}"),
            None => what.to_owned(),
        },
        since: event.map_or(row.updated_at, |event| event.at),
        on_fix_task: false,
        try_again: false,
    }
}

/// The problem of an open fix row, if it has one.
fn open_fix_problem(facts: &RowFacts<'_>) -> Option<Problem> {
    let row = facts.row;
    let problem = |reason: String, since: Timestamp, on_fix_task: bool, try_again: bool| Problem {
        reason,
        since,
        on_fix_task,
        try_again,
    };
    if let Some(task) = facts.fix_task {
        if task.state == TaskState::NeedsHuman {
            return Some(problem(
                "The fix task needs a person".into(),
                task.updated_at,
                true,
                false,
            ));
        }
        // A fix PR that someone else changed, or that keeps conflicting, waits for a person
        // until a new attempt of the task revises it.
        let revised = facts
            .fix_events
            .iter()
            .rev()
            .find(|event| event.kind == "attempt.created")
            .map_or(0, |event| event.id);
        if let Some(mr) = open_fix_pr(facts)
            && let Some(event) = facts.fix_events.iter().rev().find(|event| {
                event.kind == "fix.needs_attention"
                    && event.id > revised
                    && event.payload["number"] == mr.number
            })
        {
            return Some(problem(
                format!(
                    "Fix PR #{} waits for a person: {}",
                    mr.number,
                    reason(event).unwrap_or_else(|| "it cannot be revised".into())
                ),
                event.at,
                true,
                false,
            ));
        }
    }
    // The latest of the events that start or settle a fix decides whether a failed issue close
    // or a declined fix still stands.
    let latest = facts.events.iter().rev().find(|event| {
        matches!(
            event.kind.as_str(),
            "fix.declined"
                | "fix.issue_close_failed"
                | "fix.issue_close_refused"
                | "improvement.write_refused"
                | "fix.retry_requested"
                | "fix.admitted"
                | "fix.merged"
                | "fix.no_longer_applies"
        )
    });
    if row.declined {
        let event = latest.filter(|event| event.kind == "fix.declined");
        return Some(problem(
            match event.and_then(|event| event.payload["number"].as_u64()) {
                Some(number) => format!("Fix PR #{number} was closed without merging"),
                None => "The fix PR was closed without merging".into(),
            },
            event.map_or(row.updated_at, |event| event.at),
            false,
            true,
        ));
    }
    if row.close_comment.is_none()
        && let Some(event) = latest.filter(|event| {
            matches!(
                event.kind.as_str(),
                "fix.issue_close_failed" | "fix.issue_close_refused" | "improvement.write_refused"
            )
        })
    {
        let detail = reason(event).unwrap_or_else(|| "the forge refused it".into());
        return Some(problem(
            format!("ArtiDezi could not close the issue: {detail}"),
            event.at,
            false,
            false,
        ));
    }
    if let Some(reason) = facts.foreign.filter(|_| row.fix_task_id.is_none()) {
        return Some(problem(
            format!("The issue is no longer the one ArtiDezi opened: {reason}"),
            row.updated_at,
            false,
            false,
        ));
    }
    if let Some(task) = facts.fix_task
        && task.state == TaskState::Closed
        && open_fix_pr(facts).is_none()
        && !row.fixed
        && row.close_comment.is_none()
    {
        return Some(problem(
            "The fix task was closed without a fix".into(),
            task.updated_at,
            false,
            true,
        ));
    }
    None
}

/// The badge of a row whose issue ArtiDezi opened, or whose write failed.
pub fn badge(facts: &RowFacts<'_>) -> Badge {
    let row = facts.row;
    match row.state {
        state if state.issue_ended() => {
            // A fix PR someone else changed is left open for a person.
            if let Some(mr) = open_fix_pr(facts)
                && let Some(event) = facts.events.iter().rev().find(|event| {
                    event.kind == "improvement.fix_left_open"
                        && event.payload["number"] == mr.number
                })
            {
                return Badge::NeedsAttention(Problem {
                    reason: format!(
                        "Fix PR #{} was left open: {}",
                        mr.number,
                        reason(event).unwrap_or_else(|| "someone else changed it".into())
                    ),
                    since: event.at,
                    on_fix_task: false,
                    try_again: false,
                });
            }
            Badge::Closed
        }
        ImprovementIssueState::Refused
        | ImprovementIssueState::Failed
        | ImprovementIssueState::Conflict => Badge::NeedsAttention(write_problem(facts)),
        ImprovementIssueState::Open if row.kind == ImprovementIssueKind::ReportOnly => {
            Badge::ReportOnly
        }
        ImprovementIssueState::Open => {
            if let Some(problem) = open_fix_problem(facts) {
                return Badge::NeedsAttention(problem);
            }
            if let Some(task) = facts.fix_task {
                if open_fix_pr(facts).is_some() && task.state != TaskState::Working {
                    return Badge::FixReady;
                }
                if !task.state.is_terminal() {
                    return Badge::FixInProgress;
                }
            }
            Badge::Waiting(waiting_reason(facts))
        }
        // Not reported on the forge (yet): the task page shows these with their state.
        _ => Badge::Waiting(waiting_reason(facts)),
    }
}

/// Why an open fix row waits.
pub fn waiting_reason(facts: &RowFacts<'_>) -> Reason {
    let row = facts.row;
    if row.close_comment.is_some() || row.fixed {
        return if row.fixed {
            "Fix merged; closing the issue".into()
        } else {
            "No longer applies; closing the issue".into()
        };
    }
    if row.state == ImprovementIssueState::Pending {
        return "Waiting for the verdict's delivery".into();
    }
    if row.gate.is_none() {
        return match &facts.source {
            Some(source) => format!("Waiting for {source} to land").into(),
            None => "Waiting for the change to land".into(),
        };
    }
    let queue = facts.queue;
    if !queue.first_batch {
        return "Waiting for an earlier batch".into();
    }
    // Admission's rule: a batch waits while it does not fit in the free slots and a slot is taken.
    let taken = facts.slot_holders.len() as u32;
    match queue.slots {
        Some(slots) if taken > 0 && taken + queue.batch_rows > slots => {
            slot_wait(&row.remote, facts.slot_holders)
        }
        Some(_) => "Starting soon".into(),
        None => "Waiting: the project no longer fixes improvements".into(),
    }
}

/// The state of a row as the assessing task's Improvements panel names it.
pub fn state_label(row: &ImprovementIssue) -> &'static str {
    match row.state {
        ImprovementIssueState::Pending => "Waiting",
        ImprovementIssueState::WouldOpen => "Would open",
        ImprovementIssueState::Open => "Opened",
        ImprovementIssueState::Covered => "Already covered",
        ImprovementIssueState::DuplicateTitle => "Skipped as duplicate",
        ImprovementIssueState::ClosedTitle => "Not raised again",
        ImprovementIssueState::Superseded => "Dropped as superseded",
        ImprovementIssueState::Refused => "Refused",
        ImprovementIssueState::Failed => "Failed",
        ImprovementIssueState::Conflict => "Conflict",
        ImprovementIssueState::Closed if row.fixed => "Fixed",
        ImprovementIssueState::Closed => "Closed",
        ImprovementIssueState::Unlabelled => "Label removed",
        ImprovementIssueState::Gone => "Deleted",
    }
}

/// How a page refers to the assessed change from a row's repository.
fn source_reference(task: &Task, row: &ImprovementIssue) -> Option<String> {
    let policy: serde_json::Value = serde_json::from_str(&task.policy_snapshot).ok()?;
    let source = policy.get("source_pull_request")?;
    let number = source.get("number")?.as_u64()?;
    let repository = source.get("repository_id")?.as_str()?;
    let remote = policy
        .get("repositories")?
        .get(repository)?
        .get("remote")?
        .as_str()?;
    Some(if remote.eq_ignore_ascii_case(&row.remote) {
        format!("#{number}")
    } else {
        format!("{remote}#{number}")
    })
}

/// A row with what its standing was derived from.
#[derive(Clone, Debug)]
pub struct RowView {
    pub row: ImprovementIssue,
    pub badge: Badge,
    /// The assessing task's number.
    pub task_number: Option<i64>,
    pub fix_task: Option<Task>,
    /// The current fix task's PRs.
    pub fix_prs: Vec<PublishedMergeRequest>,
}

impl RowView {
    pub fn open_fix_pr(&self) -> Option<&PublishedMergeRequest> {
        self.fix_prs
            .iter()
            .find(|mr| mr.state == MergeRequestState::Open)
    }
}

/// Loads the facts of rows from the database, reading each task's events and each project's
/// queue once.
pub struct Standings<'a> {
    db: &'a Db,
    config: &'a Config,
    tasks: BTreeMap<String, Option<Task>>,
    events: BTreeMap<String, Vec<Event>>,
    prs: BTreeMap<String, Vec<PublishedMergeRequest>>,
    queues: BTreeMap<String, (Vec<ImprovementIssue>, Vec<SlotHolder>)>,
}

impl<'a> Standings<'a> {
    pub fn new(db: &'a Db, config: &'a Config) -> Self {
        Self {
            db,
            config,
            tasks: BTreeMap::new(),
            events: BTreeMap::new(),
            prs: BTreeMap::new(),
            queues: BTreeMap::new(),
        }
    }

    /// Tasks already loaded, so that they are not read again.
    pub fn with_tasks(mut self, tasks: impl IntoIterator<Item = Task>) -> Self {
        for task in tasks {
            self.tasks.insert(task.id.clone(), Some(task));
        }
        self
    }

    fn task(&mut self, id: &str) -> Result<Option<Task>> {
        if !self.tasks.contains_key(id) {
            let task = match self.db.get_task(id) {
                Ok(task) => Some(task),
                Err(artidezi_store::StoreError::NotFound { .. }) => None,
                Err(error) => return Err(error.into()),
            };
            self.tasks.insert(id.to_owned(), task);
        }
        Ok(self.tasks[id].clone())
    }

    fn load_events(&mut self, task_id: &str) -> Result<()> {
        if !self.events.contains_key(task_id) {
            let events = self.db.list_events(task_id)?;
            self.events.insert(task_id.to_owned(), events);
        }
        Ok(())
    }

    fn load_prs(&mut self, task_id: &str) -> Result<()> {
        if !self.prs.contains_key(task_id) {
            let prs = self.db.list_merge_requests(task_id)?;
            self.prs.insert(task_id.to_owned(), prs);
        }
        Ok(())
    }

    fn queue(&mut self, project: &str) -> Result<&(Vec<ImprovementIssue>, Vec<SlotHolder>)> {
        if !self.queues.contains_key(project) {
            let waiting = self.db.waiting_fix_rows(project)?;
            let mut holders = Vec::new();
            for row in self.db.fix_slot_holders(project)? {
                let task = match &row.fix_task_id {
                    Some(id) => {
                        self.load_prs(id)?;
                        self.task(id)?
                    }
                    None => None,
                };
                let prs = row
                    .fix_task_id
                    .as_ref()
                    .map_or(&[][..], |id| &self.prs[id][..]);
                holders.push(SlotHolder::new(&row, task.as_ref(), prs));
            }
            self.queues.insert(project.to_owned(), (waiting, holders));
        }
        Ok(&self.queues[project])
    }

    fn position(&mut self, row: &ImprovementIssue) -> Result<QueuePosition> {
        let slots = self
            .config
            .projects
            .get(&row.project)
            .and_then(|project| project.improvements.as_ref())
            .map(|improvements| improvements.max_open_fix_prs);
        let (waiting, _) = self.queue(&row.project)?;
        let batch = |other: &ImprovementIssue| (other.fix_queued_at, other.task_id.clone());
        let first = waiting.first().map(batch);
        let mine = waiting
            .iter()
            .find(|other| other.finding_id == row.finding_id);
        Ok(QueuePosition {
            first_batch: mine.is_some_and(|mine| Some(batch(mine)) == first),
            batch_rows: mine.map_or(0, |mine| {
                waiting
                    .iter()
                    .filter(|other| batch(other) == batch(mine))
                    .count() as u32
            }),
            slots,
        })
    }

    /// The standing of one row.
    pub fn view(&mut self, row: &ImprovementIssue) -> Result<RowView> {
        let assessment = self.task(&row.task_id)?;
        let fix_task = match &row.fix_task_id {
            Some(id) => self.task(id)?,
            None => None,
        };
        self.load_events(&row.task_id)?;
        if let Some(task) = &fix_task {
            self.load_events(&task.id)?;
            self.load_prs(&task.id)?;
        }
        let foreign = if row.kind == ImprovementIssueKind::Fix
            && row.state == ImprovementIssueState::Open
            && row.fix_task_id.is_none()
        {
            self.db
                .fix_context(&row.finding_id)?
                .and_then(|(context, _)| context.foreign)
        } else {
            None
        };
        let queue = if row.gate.is_some() && row.fix_task_id.is_none() {
            self.position(row)?
        } else {
            QueuePosition::default()
        };
        let slot_holders = match self.queues.get(&row.project) {
            Some((_, holders)) if row.gate.is_some() && row.fix_task_id.is_none() => {
                holders.clone()
            }
            _ => Vec::new(),
        };
        let empty = Vec::new();
        let fix_prs = fix_task.as_ref().map_or(&empty, |task| &self.prs[&task.id]);
        let fix_events = fix_task
            .as_ref()
            .map_or(&[][..], |task| &self.events[&task.id][..]);
        let facts = RowFacts {
            row,
            events: self.events[&row.task_id]
                .iter()
                .filter(|event| event.payload["finding_id"] == row.finding_id.as_str())
                .collect(),
            fix_task: fix_task.as_ref(),
            fix_prs,
            fix_events,
            foreign: foreign.as_deref(),
            source: assessment
                .as_ref()
                .and_then(|task| source_reference(task, row)),
            queue,
            slot_holders: &slot_holders,
        };
        let badge = badge(&facts);
        Ok(RowView {
            row: row.clone(),
            badge,
            task_number: assessment.as_ref().map(|task| task.number),
            fix_prs: fix_prs.clone(),
            fix_task,
        })
    }
}

/// How long a problem that leaves nothing to act on stays an attention item: findings that were
/// rejected or never arrived, and findings whose issue could not be opened. A digest reports it
/// well within this time.
pub const NOTICE_SECONDS: i64 = 14 * 86_400;

/// An attention item: its subject, project, classification and details.
pub type RowItem = (
    String,
    String,
    crate::attention::Classification,
    AttentionDetails,
);

/// The attention items of improvement rows and findings, from stored state only: open
/// report-only issues and rows that need a person. Fix tasks' own items come from their task;
/// the second value names the fix tasks with a problem their state does not show, and since when.
pub fn row_items(
    db: &Db,
    config: &Config,
    tasks: &BTreeMap<String, Task>,
    now: Timestamp,
) -> Result<(Vec<RowItem>, BTreeMap<String, Timestamp>)> {
    use crate::attention::Classification;
    let notice = SignedDuration::from_secs(NOTICE_SECONDS);
    let mut standings = Standings::new(db, config).with_tasks(tasks.values().cloned());
    let mut items = Vec::new();
    let mut fix_problems = BTreeMap::new();
    for row in db.all_improvement_issues()? {
        let candidate = match row.state {
            ImprovementIssueState::Open => true,
            ImprovementIssueState::Refused
            | ImprovementIssueState::Failed
            | ImprovementIssueState::Conflict => now - row.updated_at < notice,
            // Only a fix PR left open after its issue ended still needs a person; leaving it open
            // records an observation, which keeps ended rows cheap on every pass.
            state if state.issue_ended() => row.fix_task_id.is_some() && row.observation.is_some(),
            _ => false,
        };
        if !candidate {
            continue;
        }
        let view = standings.view(&row)?;
        let (reason, since) = match &view.badge {
            Badge::ReportOnly => (
                "report_only",
                standings.events[&row.task_id]
                    .iter()
                    .find(|event| {
                        event.kind == "improvement.issue_opened"
                            && event.payload["finding_id"] == row.finding_id.as_str()
                    })
                    .map_or(row.created_at, |event| event.at),
            ),
            Badge::NeedsAttention(problem) if !problem.on_fix_task => {
                ("fix_needs_attention", problem.since)
            }
            Badge::NeedsAttention(problem) => {
                if let Some(task) = &view.fix_task {
                    fix_problems.insert(task.id.clone(), problem.since.min(now));
                }
                continue;
            }
            _ => continue,
        };
        let label = match (row.issue_number, row.covered_issue) {
            (Some(number), _) | (None, Some(number)) => format!("{} #{number}", row.remote),
            (None, None) => format!("{} · improvement", row.remote),
        };
        // Like an incoming change, an issue links to the task that works on it, otherwise to its
        // row on the Improvements page, which links the issue on the forge.
        let task_number = view.fix_task.as_ref().map(|task| task.number);
        let finding_id = (task_number.is_none()
            && row.issue_number.is_some()
            && row.state == ImprovementIssueState::Open)
            .then(|| row.finding_id.clone());
        let task_number = task_number
            .or(view.task_number)
            .filter(|_| finding_id.is_none());
        items.push((
            format!("improvement:{}", row.finding_id),
            row.project.clone(),
            Classification {
                kind: AttentionKind::Decision,
                reason,
                since: since.min(now),
            },
            AttentionDetails {
                label,
                task_number,
                finding_id,
                untrusted_title: row.title.clone().unwrap_or_default(),
                ..AttentionDetails::default()
            },
        ));
    }
    // Findings that were dropped as a whole or never arrived: a notice on the assessing task.
    for findings in db.troubled_improvement_findings(now - notice)? {
        let Some(task) = tasks.get(&findings.task_id) else {
            continue;
        };
        items.push((
            format!("findings:{}", findings.attempt_id),
            task.project.clone(),
            Classification {
                kind: AttentionKind::Decision,
                reason: "fix_needs_attention",
                since: findings.updated_at.min(now),
            },
            AttentionDetails {
                label: format!("Task #{} · findings", task.number),
                task_number: Some(task.number),
                untrusted_title: findings.reason.clone().unwrap_or_default(),
                ..AttentionDetails::default()
            },
        ));
    }
    Ok((items, fix_problems))
}

#[cfg(test)]
mod tests {
    use super::*;
    use artidezi_contract::time::SignedDuration;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::parse_rfc3339("2026-01-01T00:00:00Z").unwrap()
            + SignedDuration::from_secs(seconds)
    }

    fn row() -> ImprovementIssue {
        ImprovementIssue {
            finding_id: "att:0".into(),
            task_id: "assessment".into(),
            attempt_id: "att".into(),
            entry_index: 0,
            project: "app".into(),
            repository_id: "app".into(),
            forge: "forge".into(),
            forge_api_base_url: None,
            forge_bot_login: Some("artidezi".into()),
            remote: "org/app".into(),
            kind: ImprovementIssueKind::Fix,
            entry: ImprovementEntry::New,
            covered_issue: None,
            title: Some("Drop a setting".into()),
            state: ImprovementIssueState::Open,
            issue_number: Some(12),
            issue_url: None,
            retry_count: 0,
            next_attempt_at: None,
            declined: false,
            fix_task_id: None,
            created_at: at(0),
            updated_at: at(10),
            gate: None,
            fix_queued_at: None,
            fixed: false,
            close_comment: None,
            observed_at: None,
            observation: None,
        }
    }

    fn event(id: i64, kind: &str, payload: serde_json::Value) -> Event {
        Event {
            id,
            at: at(100 + id),
            task_id: Some("assessment".into()),
            attempt_id: None,
            actor: "orchestrator".into(),
            kind: kind.into(),
            payload,
        }
    }

    fn fix_task(state: TaskState) -> Task {
        Task {
            id: "fix".into(),
            number: 40,
            project: "app".into(),
            kind: TaskKind::Improvement,
            created_at: at(50),
            updated_at: at(60),
            created_by: "orchestrator".into(),
            instructions: "Fix #12".into(),
            delivery_mode: artidezi_config::model::DeliveryMode::MergeRequest,
            agent_profile: "default".into(),
            policy_snapshot: "{}".into(),
            policy_digest: String::new(),
            state,
            repositories: vec![],
        }
    }

    fn pr(state: MergeRequestState) -> PublishedMergeRequest {
        PublishedMergeRequest {
            task_id: "fix".into(),
            repository_id: "app".into(),
            forge: "forge".into(),
            number: 45,
            url: "https://forge.example/org/app/pulls/45".into(),
            source_branch: "artidezi/fix".into(),
            head_commit: "a".repeat(40),
            state,
            updated_at: at(70),
        }
    }

    fn facts<'a>(
        row: &'a ImprovementIssue,
        events: &'a [Event],
        fix: Option<&'a Task>,
        prs: &'a [PublishedMergeRequest],
        fix_events: &'a [Event],
    ) -> RowFacts<'a> {
        RowFacts {
            row,
            events: events.iter().collect(),
            fix_task: fix,
            fix_prs: prs,
            fix_events,
            foreign: None,
            source: Some("#6".into()),
            queue: QueuePosition::default(),
            slot_holders: &[],
        }
    }

    fn label(badge: &Badge) -> String {
        match badge {
            Badge::Waiting(reason) => format!("Waiting: {}", reason.text()),
            Badge::NeedsAttention(problem) => format!("Needs attention: {}", problem.reason),
            other => other.label().into(),
        }
    }

    #[test]
    fn waiting_rows_say_what_they_wait_for() {
        let mut row = row();
        assert_eq!(
            label(&badge(&facts(&row, &[], None, &[], &[]))),
            "Waiting: Waiting for #6 to land"
        );
        row.gate = Some(FixGate::Landed);
        let mut queued = facts(&row, &[], None, &[], &[]);
        queued.queue = QueuePosition {
            first_batch: false,
            batch_rows: 1,
            slots: Some(3),
        };
        assert_eq!(
            label(&badge(&queued)),
            "Waiting: Waiting for an earlier batch"
        );
        queued.queue.first_batch = true;
        assert_eq!(label(&badge(&queued)), "Waiting: Starting soon");
        row.fixed = true;
        assert_eq!(
            label(&badge(&facts(&row, &[], None, &[], &[]))),
            "Waiting: Fix merged; closing the issue"
        );
    }

    #[test]
    fn rows_waiting_for_a_slot_name_what_holds_it() {
        let mut row = row();
        row.issue_number = Some(17);
        row.gate = Some(FixGate::Landed);
        let mut holder_row = row.clone();
        holder_row.issue_number = Some(16);
        let human = fix_task(TaskState::NeedsHuman);
        let holders = [SlotHolder::new(&holder_row, Some(&human), &[])];
        let mut waiting = facts(&row, &[], None, &[], &[]);
        waiting.queue = QueuePosition {
            first_batch: true,
            batch_rows: 1,
            slots: Some(1),
        };
        waiting.slot_holders = &holders;
        let Badge::Waiting(reason) = badge(&waiting) else {
            panic!("a row without a free slot waits");
        };
        assert_eq!(
            reason.text(),
            "Waiting for a fix slot: #16's fix needs a person"
        );
        assert_eq!(reason.0[2], Part::Task("#16's fix".into(), 40));

        // An open fix PR is named as one; an issue in another repository by its repository.
        let review = fix_task(TaskState::AwaitingReview);
        let open = [pr(MergeRequestState::Open)];
        let mut other = holder_row.clone();
        other.remote = "org/lib".into();
        let working = fix_task(TaskState::Working);
        let holders = [
            SlotHolder::new(&holder_row, Some(&review), &open),
            SlotHolder::new(&other, Some(&working), &[]),
        ];
        waiting.slot_holders = &holders[..1];
        let Badge::Waiting(reason) = badge(&waiting) else {
            panic!("a row without a free slot waits");
        };
        assert_eq!(
            reason.text(),
            "Waiting for a fix slot: fix PR #45 for #16 is open"
        );
        assert_eq!(
            reason.0[2],
            Part::Url(
                "fix PR #45".into(),
                "https://forge.example/org/app/pulls/45".into()
            )
        );
        waiting.slot_holders = &holders[1..];
        assert_eq!(
            label(&badge(&waiting)),
            "Waiting: Waiting for a fix slot: org/lib#16's fix is in progress"
        );
        // Several holders: the one that needs a person first, and a count.
        waiting.queue.slots = Some(2);
        let holders = [
            holders[0].clone(),
            holders[1].clone(),
            SlotHolder::new(&holder_row, Some(&human), &[]),
        ];
        waiting.slot_holders = &holders;
        assert_eq!(
            label(&badge(&waiting)),
            "Waiting: Waiting for a fix slot: #16's fix needs a person, and 2 more"
        );
        // A batch that fits in the free slots starts.
        waiting.queue.slots = Some(4);
        assert_eq!(label(&badge(&waiting)), "Waiting: Starting soon");
        // A terminal fix task whose publication is unsettled.
        let done = fix_task(TaskState::Done);
        waiting.queue.slots = Some(1);
        let holders = [SlotHolder::new(&holder_row, Some(&done), &[])];
        waiting.slot_holders = &holders;
        assert_eq!(
            label(&badge(&waiting)),
            "Waiting: Waiting for a fix slot: #16's fix PR is not confirmed yet"
        );
    }

    #[test]
    fn fix_tasks_and_their_prs_decide_progress_and_review() {
        let mut row = row();
        row.gate = Some(FixGate::Landed);
        row.fix_task_id = Some("fix".into());
        let working = fix_task(TaskState::Working);
        assert_eq!(
            badge(&facts(&row, &[], Some(&working), &[], &[])),
            Badge::FixInProgress
        );
        let review = fix_task(TaskState::AwaitingReview);
        let open = [pr(MergeRequestState::Open)];
        assert_eq!(
            badge(&facts(&row, &[], Some(&review), &open, &[])),
            Badge::FixReady
        );
        // A PR someone else pushed to waits for a person until a revision.
        let pushed = [event(
            5,
            "fix.needs_attention",
            serde_json::json!({"number": 45, "reason": "someone else pushed to the fix PR's branch"}),
        )];
        assert_eq!(
            label(&badge(&facts(&row, &[], Some(&review), &open, &pushed))),
            "Needs attention: Fix PR #45 waits for a person: someone else pushed to the fix PR's branch"
        );
        let revised = [
            pushed[0].clone(),
            event(6, "attempt.created", serde_json::json!({})),
        ];
        assert_eq!(
            badge(&facts(&row, &[], Some(&review), &open, &revised)),
            Badge::FixReady
        );
        let human = fix_task(TaskState::NeedsHuman);
        let Badge::NeedsAttention(problem) = badge(&facts(&row, &[], Some(&human), &[], &[]))
        else {
            panic!("a fix task needing a person needs attention");
        };
        assert!(problem.on_fix_task && !problem.try_again);
        let closed = fix_task(TaskState::Closed);
        let Badge::NeedsAttention(problem) = badge(&facts(&row, &[], Some(&closed), &[], &[]))
        else {
            panic!("a fix task closed without a fix needs attention");
        };
        assert_eq!(problem.reason, "The fix task was closed without a fix");
        assert!(problem.try_again && !problem.on_fix_task);
    }

    #[test]
    fn declined_fixes_and_failed_closes_stand_until_resolved() {
        let mut row = row();
        row.fix_task_id = Some("fix".into());
        row.declined = true;
        let done = fix_task(TaskState::Done);
        let closed = [pr(MergeRequestState::Closed)];
        let declined = [event(1, "fix.declined", serde_json::json!({"number": 45}))];
        let Badge::NeedsAttention(problem) =
            badge(&facts(&row, &declined, Some(&done), &closed, &[]))
        else {
            panic!("a declined fix needs attention");
        };
        assert_eq!(problem.reason, "Fix PR #45 was closed without merging");
        assert!(problem.try_again);

        row.declined = false;
        row.fixed = true;
        let failed = [
            event(1, "fix.merged", serde_json::json!({})),
            event(
                2,
                "fix.issue_close_failed",
                serde_json::json!({"reason": "closing the issue failed: 403"}),
            ),
        ];
        assert_eq!(
            label(&badge(&facts(&row, &failed, Some(&done), &[], &[]))),
            "Needs attention: ArtiDezi could not close the issue: closing the issue failed: 403"
        );
        // Ended issues are closed, whatever happened before.
        row.state = ImprovementIssueState::Closed;
        assert_eq!(
            badge(&facts(&row, &failed, Some(&done), &[], &[])),
            Badge::Closed
        );
        // Unless a fix PR someone else changed was left open.
        let open = [pr(MergeRequestState::Open)];
        let left = [event(
            3,
            "improvement.fix_left_open",
            serde_json::json!({"number": 45, "reason": "the PR's head changed"}),
        )];
        assert_eq!(
            label(&badge(&facts(&row, &left, Some(&done), &open, &[]))),
            "Needs attention: Fix PR #45 was left open: the PR's head changed"
        );
    }

    #[test]
    fn report_only_and_unwritten_rows() {
        let mut row = row();
        row.kind = ImprovementIssueKind::ReportOnly;
        assert_eq!(badge(&facts(&row, &[], None, &[], &[])), Badge::ReportOnly);
        row.state = ImprovementIssueState::Refused;
        let refused = [event(
            1,
            "improvement.write_refused",
            serde_json::json!({"reason": "no publish handler"}),
        )];
        assert_eq!(
            label(&badge(&facts(&row, &refused, None, &[], &[]))),
            "Needs attention: Current configuration no longer allows the write: no publish handler"
        );
        assert_eq!(state_label(&row), "Refused");
        row.state = ImprovementIssueState::WouldOpen;
        assert_eq!(state_label(&row), "Would open");
    }
}
