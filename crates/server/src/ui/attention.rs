// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
// SPDX-License-Identifier: Apache-2.0

//! The Attention page: what needs a person, grouped by project, with per-user snoozes.

use super::*;
use std::collections::BTreeMap;

/// Filter tabs, in page order. `system` is shown to administrators only.
pub(in super::super) const TABS: &[&str] = &["decision", "people", "stuck", "system", "snoozed"];

/// Snooze choices: form value, menu label and duration (`None` until the item changes).
pub(in super::super) const SNOOZES: &[(&str, &str, Option<i64>)] = &[
    ("1d", "1 day", Some(86_400)),
    ("7d", "7 days", Some(7 * 86_400)),
    ("30d", "30 days", Some(30 * 86_400)),
    ("change", "Until it changes", None),
];

/// Activity of the projects a user can read, for the strip above the items.
pub(in super::super) struct AttentionSummary {
    pub working: usize,
    pub waiting_for_ci: usize,
    pub waiting_to_retry: usize,
    pub oldest_wait: Option<Timestamp>,
    pub workers_online: usize,
    pub workers_total: usize,
}

/// The items a user may see: their readable projects, plus instance problems for administrators.
pub(in super::super) fn visible(access: &Access, item: &AttentionItem) -> bool {
    match (&item.project, item.kind) {
        (_, AttentionKind::System) | (None, _) => access.is_admin(),
        (Some(project), _) => access.can_read(project),
    }
}

fn snooze_of<'a>(
    snoozes: &'a [AttentionSnooze],
    item: &AttentionItem,
    now: Timestamp,
) -> Option<&'a AttentionSnooze> {
    snoozes.iter().find(|snooze| snooze.hides(item, now))
}

/// Which tab shows an item now, if any: not yet eligible items are hidden, snoozed ones are
/// under Snoozed whatever their kind.
pub(in super::super) fn tab_of(
    item: &AttentionItem,
    snoozes: &[AttentionSnooze],
    now: Timestamp,
) -> Option<&'static str> {
    if snooze_of(snoozes, item, now).is_some() {
        return Some("snoozed");
    }
    if !item.eligible(now) {
        return None;
    }
    match item.kind {
        AttentionKind::Decision => Some("decision"),
        AttentionKind::People => Some("people"),
        AttentionKind::Stuck => Some("stuck"),
        AttentionKind::System | AttentionKind::Unknown => Some("system"),
    }
}

/// The navigation badge: eligible, unsnoozed items the user can see.
pub(in super::super) fn count(
    access: &Access,
    items: &[AttentionItem],
    snoozes: &[AttentionSnooze],
    now: Timestamp,
) -> usize {
    items
        .iter()
        .filter(|item| visible(access, item))
        .filter(|item| matches!(tab_of(item, snoozes, now), Some(tab) if tab != "snoozed"))
        .count()
}

/// How long an item has been open, in words.
pub(in super::super) fn waiting(opened: Timestamp, now: Timestamp) -> String {
    format!("waiting {}", attention_age(opened, now))
}

fn absolute(at: Timestamp, timezone: &str) -> (String, String) {
    let zone = time_zone(timezone).unwrap_or(TimeZone::UTC);
    let local = at.as_jiff().to_zoned_datetime(zone);
    (
        local.strftime("%b %-d, %H:%M %Z").to_string(),
        format!(
            "{} ({timezone})",
            local.strftime("%Y-%m-%d %H:%M:%S %Z UTC%:z")
        ),
    )
}

/// The subject's page: in ArtiDezi, or on the forge for observed issues and pull requests.
fn link(item: &AttentionItem) -> String {
    item.link("")
}

fn hidden_fields(token: &Session, item: &AttentionItem, tab: &str) -> String {
    format!(
        r#"{}<input type="hidden" name="subject" value="{}"><input type="hidden" name="episode" value="{}"><input type="hidden" name="revision" value="{}"><input type="hidden" name="tab" value="{}">"#,
        csrf(token),
        e(&item.subject),
        item.episode,
        item.revision,
        e(tab)
    )
}

pub(in super::super) fn snooze_item_key(item: &AttentionItem) -> String {
    format!("{}:{}:{}", item.episode, item.revision, item.subject)
}

fn bulk_snooze(token: &Session, groups: &BTreeMap<Option<&str>, Vec<&AttentionItem>>) -> String {
    let count: usize = groups.values().map(Vec::len).sum();
    let noun = if count == 1 { "item" } else { "items" };
    let mut body = format!(
        r#"<details class="attention-bulk"><summary class="button secondary">Snooze all indefinitely</summary>
<form method="post" action="/attention/snooze-all-people">
<p id="people-snooze-scope">Hide the {count} {noun} shown here across your readable projects. Restore an item individually on the <a class="text-link" href="/attention?tab=snoozed">Snoozed</a> tab. Items return if they change.</p>{}"#,
        csrf(token)
    );
    for item in groups.values().flatten() {
        write!(
            body,
            r#"<input type="hidden" name="item" value="{}">"#,
            e(&snooze_item_key(item))
        )
        .unwrap();
    }
    write!(
        body,
        r#"<button class="button soft" type="submit" aria-describedby="people-snooze-scope">Snooze {count} {noun}</button></form></details>"#
    )
    .unwrap();
    body
}

fn snooze_control(token: &Session, item: &AttentionItem, tab: &str) -> String {
    let fields = hidden_fields(token, item, tab);
    let options: String = SNOOZES
        .iter()
        .map(|(value, label, _)| {
            format!(r#"<button type="submit" name="duration" value="{value}">{label}</button>"#)
        })
        .collect();
    format!(
        r#"<div class="snooze"><form method="post" action="/attention/snooze">{fields}<button class="snooze-main" type="submit" name="duration" value="7d">{}Snooze 7 days</button></form><details class="snooze-menu"><summary class="snooze-toggle" aria-label="More snooze options for {}"><span aria-hidden="true">▾</span></summary><form class="snooze-options" method="post" action="/attention/snooze">{fields}{options}</form></details></div>"#,
        icon("clock"),
        e(&item.details.label)
    )
}

fn unsnooze_control(
    token: &Session,
    item: &AttentionItem,
    snooze: &AttentionSnooze,
    tab: &str,
) -> String {
    let until = snooze.until.map_or_else(
        || "Snoozed until it changes".to_owned(),
        |until| {
            let (text, title) = absolute(until, &token.access.timezone);
            format!(
                r#"Snoozed until <time datetime="{}" title="{}">{}</time>"#,
                until.to_rfc3339(),
                e(&title),
                e(&text)
            )
        },
    );
    format!(
        r#"<div class="snooze snoozed"><span class="snooze-until">{until}</span><form method="post" action="/attention/unsnooze">{}<button class="button secondary" type="submit">Unsnooze</button></form></div>"#,
        hidden_fields(token, item, tab)
    )
}

/// The pill's colour classes: reviews and merges use the review amber of the Tasks page, report-only
/// issues the colour of their badge on the Improvements page; other decisions are stopped work that
/// needs intervention.
fn pill_class(item: &AttentionItem) -> String {
    match (item.kind, item.reason.as_str()) {
        (AttentionKind::Decision, "review_needed" | "merge_needed" | "fix_review_needed") => {
            "decision review".into()
        }
        (AttentionKind::Decision, "report_only") => "decision report_only".into(),
        (kind, _) => kind.as_str().into(),
    }
}

fn row(
    token: &Session,
    item: &AttentionItem,
    snooze: Option<&AttentionSnooze>,
    tab: &str,
    now: Timestamp,
) -> String {
    let (opened, opened_title) = absolute(item.opened_at, &token.access.timezone);
    let title = if item.details.untrusted_title.trim().is_empty() {
        String::new()
    } else {
        format!(
            r#"<em class="untrusted-title" title="Text from the forge or the task">“{}”</em><span class="meta-separator" aria-hidden="true">·</span>"#,
            e(&short(item.details.untrusted_title.trim(), 140))
        )
    };
    let action = match snooze {
        Some(snooze) => unsnooze_control(token, item, snooze, tab),
        None => snooze_control(token, item, tab),
    };
    format!(
        r#"<div class="attention-row"><div class="attention-main"><h3 class="task-heading"><a class="text-link attention-link{}" href="{}"{}>{}</a><span class="status attention-pill {}">{}</span></h3><div class="task-meta">{title}<time datetime="{}" title="Open since {} — {}" data-waiting-time>{}</time></div></div><div class="attention-actions">{action}</div></div>"#,
        if item.links_to_forge() {
            " forge-link"
        } else {
            ""
        },
        e(&link(item)),
        if item.links_to_forge() {
            r#" target="_blank" rel="noopener noreferrer" title="Open on the forge""#
        } else {
            ""
        },
        // Forge links share the leading forge icon, an issue's or a pull request's, and the
        // trailing external-link icon.
        if item.links_to_forge() {
            format!(
                "{}<span>{}</span>{}",
                icon(if item.details.forge_issue {
                    "forge-issue"
                } else {
                    "forge"
                }),
                e(&item.details.label),
                icon("external")
            )
        } else {
            e(&item.details.label)
        },
        pill_class(item),
        item.needed(),
        item.opened_at.to_rfc3339(),
        e(&opened),
        e(&opened_title),
        e(&waiting(item.opened_at, now))
    )
}

fn summary(summary: &AttentionSummary, token: &Session, now: Timestamp) -> String {
    let oldest = summary.oldest_wait.map_or_else(
        || "None".to_owned(),
        |at| {
            let (_, title) = absolute(at, &token.access.timezone);
            format!(
                r#"<time datetime="{}" title="{}" data-waiting-time="age">{}</time>"#,
                at.to_rfc3339(),
                e(&title),
                e(&attention_age(at, now))
            )
        },
    );
    format!(
        r#"<dl class="attention-summary" aria-label="Activity"><div><dt>Working</dt><dd>{}</dd></div><div><dt>Waiting for CI</dt><dd>{}</dd></div><div><dt>Waiting to retry</dt><dd>{}</dd></div><div><dt>Oldest automatic wait</dt><dd>{oldest}</dd></div><div><dt>Workers online</dt><dd><a class="text-link" href="/workers">{}/{}</a></dd></div></dl>"#,
        summary.working,
        summary.waiting_for_ci,
        summary.waiting_to_retry,
        summary.workers_online,
        summary.workers_total
    )
}

fn empty_state(tab: &str) -> String {
    let (title, text) = match tab {
        "stuck" => (
            "Nothing is stuck",
            "Automatic waits and retries appear here when they have not recovered within their grace period, and so do problems Renovate reports.",
        ),
        "people" => (
            "Nothing from people",
            "New issues and pull requests, replies on bot pull requests and threads waiting for an answer appear here.",
        ),
        "system" => (
            "No instance problems",
            "Problems such as no worker taking waiting work appear here.",
        ),
        "snoozed" => (
            "Nothing snoozed",
            "Snoozed items return when the snooze ends or the item changes.",
        ),
        _ => (
            "Nothing needs a decision",
            "Questions, reviews, merges and stopped work that only a person can move on appear here.",
        ),
    };
    format!(r#"<div class="empty-state"><h2>{title}</h2><p>{text}</p></div>"#)
}

pub(in super::super) fn attention(
    token: &Session,
    items: &[AttentionItem],
    snoozes: &[AttentionSnooze],
    activity: &AttentionSummary,
    tab: &str,
    digest_note: &str,
    now: Timestamp,
) -> String {
    let mut body = String::from(
        r#"<p class="muted attention-intro">What needs a person across your projects. Problems that are still recovering by themselves appear only after their grace period. A snooze ends early when the item changes.</p>"#,
    );
    body.push_str(digest_note);
    body.push_str(r#"<section class="task-board attention-board">"#);
    body.push_str(&summary(activity, token, now));
    let visible: Vec<_> = items
        .iter()
        .filter(|item| visible(&token.access, item))
        .filter_map(|item| Some((tab_of(item, snoozes, now)?, item)))
        .collect();
    body.push_str(r#"<nav class="tabs" aria-label="Filter attention items">"#);
    for (key, label, symbol) in [
        ("decision", "Needs a decision", "alert"),
        ("people", "From people", "account"),
        ("stuck", "Stuck", "clock"),
        ("system", "System", "worker"),
        ("snoozed", "Snoozed", "minus"),
    ] {
        if key == "system" && !token.access.is_admin() {
            continue;
        }
        let count = visible.iter().filter(|(of, _)| *of == key).count();
        let tone = match key {
            "decision" => "attention",
            "people" => "people",
            "stuck" => "waiting",
            "system" => "review",
            _ => "all",
        };
        write!(
            body,
            r#"<a class="filter-tab {}" href="/attention?tab={key}"{}>{}{label}<span class="filter-count {} {tone}">{count}</span></a>"#,
            if tab == key { "active" } else { "" },
            if tab == key { r#" aria-current="page""# } else { "" },
            icon(symbol),
            if count > 0 { "nonzero" } else { "" },
        )
        .unwrap();
    }
    body.push_str("</nav>");
    let mut groups: BTreeMap<Option<&str>, Vec<&AttentionItem>> = BTreeMap::new();
    for (_, item) in visible.iter().filter(|(of, _)| *of == tab) {
        groups
            .entry(item.project.as_deref())
            .or_default()
            .push(item);
    }
    if groups.is_empty() {
        body.push_str(&empty_state(tab));
    } else if tab == "people" {
        body.push_str(&bulk_snooze(token, &groups));
    }
    for (project, items) in groups {
        let heading = project.map_or_else(
            || "Instance".to_owned(),
            |project| {
                format!(
                    r#"<a class="task-project" href="/tasks?project={}">{}{}</a>"#,
                    url(project),
                    icon("project"),
                    e(project)
                )
            },
        );
        write!(
            body,
            r#"<section class="attention-group"><h2 class="attention-group-heading">{heading}<span class="small-count" title="Items">{}</span></h2>"#,
            items.len()
        )
        .unwrap();
        for item in items {
            body.push_str(&row(token, item, snooze_of(snoozes, item, now), tab, now));
        }
        body.push_str("</section>");
    }
    body.push_str("</section>");
    root_shell("Attention", token, "attention", "", &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_read_as_waiting_times() {
        let now: Timestamp = "2026-03-10T12:00:00Z".parse().unwrap();
        let ago = |seconds: i64| waiting(now - SignedDuration::from_secs(seconds), now);
        assert_eq!(ago(10), "waiting 1 minute");
        assert_eq!(ago(25 * 60), "waiting 25 minutes");
        assert_eq!(ago(3_600), "waiting 1 hour");
        assert_eq!(ago(5 * 3_600), "waiting 5 hours");
        assert_eq!(ago(30 * 3_600), "waiting 1 day");
        assert_eq!(ago(2 * 86_400), "waiting 2 days");
    }

    #[test]
    fn reviews_and_merges_use_the_review_colour() {
        let now: Timestamp = "2026-03-10T12:00:00Z".parse().unwrap();
        let item = |kind: AttentionKind, reason: &str| AttentionItem {
            subject: "task:1".into(),
            episode: 1,
            project: Some("app".into()),
            kind,
            severity: AttentionSeverity::Action,
            reason: reason.into(),
            revision: 1,
            opened_at: now,
            eligible_at: now,
            resolved_at: None,
            details: AttentionDetails::default(),
        };
        let class = |kind, reason| pill_class(&item(kind, reason));
        assert_eq!(
            class(AttentionKind::Decision, "review_needed"),
            "decision review"
        );
        assert_eq!(
            class(AttentionKind::Decision, "merge_needed"),
            "decision review"
        );
        for reason in ["question", "failed_run", "budget", "delivery_stopped"] {
            assert_eq!(class(AttentionKind::Decision, reason), "decision");
        }
        assert_eq!(class(AttentionKind::Stuck, "waiting_for_ci"), "stuck");
    }
}
