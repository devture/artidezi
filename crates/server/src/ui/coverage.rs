// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
// SPDX-License-Identifier: Apache-2.0

//! "What can I stop watching?": per repository, whether ArtiDezi's observation and the user's
//! digests cover what watching it on the forge would show.

use super::*;
use artidezi_orchestrator::coverage::{
    Check, CheckState, DigestHealth, Fix, Reason, RepositoryCoverage, Verdict, kind_label,
};
use std::collections::BTreeMap;

/// Renovate's documentation of the Dependency Dashboard that health is read from.
const RENOVATE_DASHBOARD_DOCS: &str = "https://docs.renovatebot.com/key-concepts/dashboard/";

fn check_class(state: CheckState) -> &'static str {
    match state {
        CheckState::Covered => "covered",
        CheckState::Neutral => "neutral",
        CheckState::Gap => "gap",
        CheckState::Behind => "behind",
    }
}

fn check_cell(label: &str, check: &Check) -> String {
    let detail = check
        .detail
        .as_deref()
        .map(|detail| format!(r#"<span class="coverage-detail">{}</span>"#, e(detail)))
        .unwrap_or_default();
    format!(
        r#"<td data-label="{}"><span class="coverage-state {}">{}</span>{detail}</td>"#,
        e(label),
        check_class(check.state),
        e(&check.label)
    )
}

fn digests_cell(row: &RepositoryCoverage) -> String {
    let mut body = String::new();
    for digest in &row.digests {
        let kinds: Vec<&str> = digest.kinds.iter().map(|kind| kind_label(*kind)).collect();
        let health = match digest.health {
            DigestHealth::Working => String::new(),
            DigestHealth::Paused => r#" <span class="badge paused">Paused</span>"#.into(),
            DigestHealth::Failing => r#" <span class="badge failing">Not delivered</span>"#.into(),
            DigestHealth::Unsendable => r#" <span class="badge failing">Not sent</span>"#.into(),
            DigestHealth::Unknown => r#" <span class="badge failing">Unknown</span>"#.into(),
        };
        write!(
            body,
            r##"<span class="coverage-digest"><a class="text-link" href="/account?subscription={}#subscription-form">{}</a>{health}<span class="coverage-detail">{} · {}</span></span>"##,
            url(&digest.id),
            e(&digest.name),
            super::destination_label(digest.destination),
            if kinds.is_empty() {
                "None of these kinds".to_owned()
            } else {
                kinds.join(" · ")
            }
        )
        .unwrap();
    }
    if row.digests.is_empty() {
        body.push_str(r#"<span class="coverage-state neutral">None</span>"#);
    }
    if !row.missing.is_empty() && !row.digests.is_empty() {
        let missing: Vec<&str> = row.missing.iter().map(|kind| kind_label(*kind)).collect();
        write!(
            body,
            r#"<span class="coverage-detail coverage-missing">Missing: {}</span>"#,
            missing.join(" · ")
        )
        .unwrap();
    }
    format!(r#"<td data-label="Your digests">{body}</td>"#)
}

/// Where a reason is fixed, as a link, if anywhere.
fn fix_link(fix: &Fix, row: &RepositoryCoverage, names: &BTreeMap<&str, &str>) -> String {
    let (href, label, external) = match fix {
        Fix::None => return String::new(),
        Fix::Project => (
            format!("/projects?q={}", url(&row.project)),
            "Project settings".to_owned(),
            false,
        ),
        Fix::Workers => ("/workers".to_owned(), "Workers".to_owned(), false),
        Fix::IncomingChanges => (
            format!(
                "/incoming-changes?project={}&q={}",
                url(&row.project),
                url(&row.remote)
            ),
            "Incoming changes".to_owned(),
            false,
        ),
        Fix::RenovateDashboard => (
            RENOVATE_DASHBOARD_DOCS.to_owned(),
            "About the dashboard".to_owned(),
            true,
        ),
        Fix::Notifications => (
            "/account#notifications".to_owned(),
            "Notifications".to_owned(),
            false,
        ),
        Fix::Subscription(id) => (
            format!("/account?subscription={}#subscription-form", url(id)),
            names
                .get(id.as_str())
                .map_or_else(|| "Edit digest".to_owned(), |name| format!("Edit “{name}”")),
            false,
        ),
        Fix::NewSubscription => (
            "/account?subscription=new#subscription-form".to_owned(),
            "Add a digest".to_owned(),
            false,
        ),
    };
    if external {
        format!(
            r#" <a class="text-link forge-link" href="{}" target="_blank" rel="noopener noreferrer"><span>{}</span>{}</a>"#,
            e(&href),
            e(&label),
            icon("external")
        )
    } else {
        format!(
            r#" <a class="text-link" href="{}">{}</a>"#,
            e(&href),
            e(&label)
        )
    }
}

fn verdict_class(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Safe => "safe",
        Verdict::Choice => "yours",
        Verdict::Digest => "digest",
        Verdict::Delivery | Verdict::Behind | Verdict::NotObserved => "keep",
    }
}

fn verdict_icon(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Safe => "check",
        Verdict::Choice => "minus",
        Verdict::Digest => "plus",
        Verdict::Delivery | Verdict::Behind | Verdict::NotObserved => "eye",
    }
}

fn reasons(row: &RepositoryCoverage, names: &BTreeMap<&str, &str>) -> String {
    if row.reasons.is_empty() {
        // Only what the row observes: Renovate left out by choice is not claimed.
        let mut covered = vec!["decisions and stuck work"];
        if row.people.state == CheckState::Covered {
            covered.push("unresolved activity from people");
        }
        if row.renovate.state == CheckState::Covered {
            covered.push("Renovate problems");
        }
        let list = match covered.as_slice() {
            [rest @ .., last] if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
            _ => covered.join(""),
        };
        return format!(r#"<p class="coverage-why">Your digests cover {list} here.</p>"#);
    }
    let items: String = row
        .reasons
        .iter()
        .map(|reason: &Reason| {
            format!(
                "<li>{}{}</li>",
                e(&reason.text),
                fix_link(&reason.fix, row, names)
            )
        })
        .collect();
    format!(r#"<ul class="coverage-why">{items}</ul>"#)
}

fn row_html(row: &RepositoryCoverage, config: &Config, names: &BTreeMap<&str, &str>) -> String {
    let id = if row
        .remote
        .rsplit('/')
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case(&row.repository_id))
    {
        String::new()
    } else {
        format!(
            r#"<span class="coverage-detail">{}</span>"#,
            e(&row.repository_id)
        )
    };
    format!(
        r#"<tr class="coverage-row verdict-{}"><th scope="row" data-label="Repository"><a class="text-link forge-link" href="{}" target="_blank" rel="noopener noreferrer" title="Open on the forge, where you watch or unwatch it">{}<span>{}</span>{}</a>{id}</th>{}{}{}{}<td data-label="Verdict" class="coverage-verdict"><span class="status coverage-pill {}">{}{}</span>{}</td></tr>"#,
        verdict_class(row.verdict),
        e(&repository_url(config, &row.forge, &row.remote)),
        icon("forge"),
        e(&row.remote),
        icon("external"),
        check_cell("Decisions & stuck", &row.assessment),
        check_cell("From people", &row.people),
        check_cell("Renovate", &row.renovate),
        digests_cell(row),
        verdict_class(row.verdict),
        icon(verdict_icon(row.verdict)),
        e(&row.headline),
        reasons(row, names),
    )
}

pub(in super::super) fn coverage(
    token: &Session,
    config: &Config,
    rows: &[RepositoryCoverage],
    subscriptions: &[AttentionSubscription],
) -> String {
    let names: BTreeMap<&str, &str> = subscriptions
        .iter()
        .map(|subscription| (subscription.id.as_str(), subscription.name.as_str()))
        .collect();
    let mut body = page_heading("What can I stop watching?", "");
    body.push_str(
        r##"<section class="panel coverage-intro"><p>Watching a repository on the forge sends you every update, most of them from bots. This page shows, for each repository you can see, whether ArtiDezi would still tell you what needs you: decisions and stuck work, unresolved activity from people and Renovate problems, in a digest that reaches you.</p><p>Digests leave out on purpose what needs nobody: bots’ routine updates, conversations someone already answered, drafts, problems that recover within their grace period and items you snoozed.</p><p class="muted">Unwatching is your own choice, made on the forge; ArtiDezi only reports its coverage and changes nothing there. <strong>Safe to unwatch</strong> needs every kind observed, read recently and included in a working digest. Anything ArtiDezi cannot confirm says <strong>Keep watching</strong>. <a class="text-link" href="/account#notifications">Notifications</a></p></section>"##,
    );
    let count = |verdicts: &[Verdict]| {
        rows.iter()
            .filter(|row| verdicts.contains(&row.verdict))
            .count()
    };
    write!(
        body,
        r#"<section class="task-board coverage-board"><dl class="attention-summary coverage-summary" aria-label="Verdicts"><div><dt>Safe to unwatch</dt><dd>{}</dd></div><div><dt>Add to a digest</dt><dd>{}</dd></div><div><dt>Keep watching</dt><dd>{}</dd></div><div><dt>Your choice</dt><dd>{}</dd></div></dl>"#,
        count(&[Verdict::Safe]),
        count(&[Verdict::Digest]),
        count(&[Verdict::Delivery, Verdict::Behind, Verdict::NotObserved]),
        count(&[Verdict::Choice]),
    )
    .unwrap();
    let mut groups: BTreeMap<&str, Vec<&RepositoryCoverage>> = BTreeMap::new();
    for row in rows {
        groups.entry(row.project.as_str()).or_default().push(row);
    }
    if groups.is_empty() {
        body.push_str(r#"<div class="empty-state"><h2>No repositories</h2><p>You cannot read any project yet.</p></div>"#);
    }
    for (project, rows) in groups {
        write!(
            body,
            r#"<section class="attention-group coverage-group"><h2 class="attention-group-heading"><a class="task-project" href="/tasks?project={}">{}{}</a><span class="small-count" title="Repositories">{}</span></h2><table class="coverage-table"><colgroup><col class="coverage-col-repository"><col class="coverage-col-check" span="3"><col class="coverage-col-digests"><col class="coverage-col-verdict"></colgroup><thead><tr><th scope="col">Repository</th><th scope="col">Decisions &amp; stuck</th><th scope="col">From people</th><th scope="col">Renovate</th><th scope="col">Your digests</th><th scope="col">Verdict</th></tr></thead><tbody>"#,
            url(project),
            icon("project"),
            e(project),
            rows.len()
        )
        .unwrap();
        for row in rows {
            body.push_str(&row_html(row, config, &names));
        }
        body.push_str("</tbody></table></section>");
    }
    body.push_str("</section>");
    shell_with_breadcrumb(
        "What can I stop watching?",
        token,
        "account",
        &body,
        r#"<a href="/account">Account</a><span aria-hidden="true">/</span><span aria-current="page">What can I stop watching?</span>"#,
        false,
    )
}
