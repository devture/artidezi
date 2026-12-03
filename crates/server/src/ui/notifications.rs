// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
// SPDX-License-Identifier: Apache-2.0

//! The Notifications section of the Account page and the digest note on the Attention page.

use super::*;
use artidezi_orchestrator::digests::DestinationStatus;

/// What the Notifications section shows.
pub(in super::super) struct NotificationsView {
    /// The operator configured email digests.
    pub email_enabled: bool,
    /// The operator configured ntfy digests: the server's host, shown with the topic.
    pub ntfy_server: Option<String>,
    /// How many items one push message lists at most.
    pub ntfy_max_items: u32,
    /// The user's address, set by the operator.
    pub address: Option<String>,
    /// The user's ntfy topic, set by the operator.
    pub topic: Option<String>,
    /// Which destinations digests can be sent to now.
    pub destinations: DestinationStatus,
    pub subscriptions: Vec<AttentionSubscription>,
    /// The user's recent batches, newest first.
    pub digests: Vec<DigestBatch>,
    /// Projects the user can read, for the scope choices.
    pub projects: Vec<String>,
    pub form: Option<SubscriptionForm>,
    pub error: Option<String>,
    /// A subscription waiting for the delete confirmation (without JavaScript).
    pub confirm_delete: Option<String>,
    /// The outcome of a test digest, and the subscription it was for.
    pub test: Option<(String, TestOutcome)>,
}

/// What happened to a test digest.
#[derive(Clone, Debug)]
pub(in super::super) struct TestOutcome {
    pub sent: bool,
    pub message: String,
}

impl NotificationsView {
    /// Why a subscription with this destination is not sent now, if it is not.
    pub fn unavailable(&self, destination: DigestDestination) -> Option<&'static str> {
        self.destinations
            .unavailable(destination)
            .map(|reason| reason.reason())
    }
}

/// How a destination is named on cards and in the form.
pub(in super::super) fn destination_label(destination: DigestDestination) -> &'static str {
    match destination {
        DigestDestination::Email => "Email",
        DigestDestination::Ntfy => "ntfy",
        DigestDestination::Unknown => "Unknown destination",
    }
}

fn destination_icon(destination: DigestDestination) -> &'static str {
    match destination {
        DigestDestination::Email => "mail",
        DigestDestination::Ntfy => "phone",
        DigestDestination::Unknown => "alert",
    }
}

/// A topic name, kept on one line unless it is wider than the line.
fn topic_code(topic: &str) -> String {
    format!(r#"<code class="topic">{}</code>"#, e(topic))
}

/// The add/edit form's values, as submitted or loaded.
#[derive(Clone, Debug)]
pub(in super::super) struct SubscriptionForm {
    pub id: Option<String>,
    pub version: i64,
    pub name: String,
    pub destination: DigestDestination,
    pub cadence: DigestCadence,
    pub time: String,
    /// ISO weekday for weekly digests; shown preselected for the others.
    pub weekday: u8,
    pub scope: SubscriptionScope,
    pub projects: Vec<String>,
    pub kinds: Vec<AttentionKind>,
    pub reminder_days: Option<u32>,
    pub only_new: bool,
}

impl SubscriptionForm {
    /// The suggested first subscription: decisions, activity from people and stuck items of every
    /// project, daily.
    pub fn daily() -> Self {
        Self {
            id: None,
            version: 0,
            name: "Daily".into(),
            destination: DigestDestination::Email,
            cadence: DigestCadence::Daily,
            time: "09:00".into(),
            weekday: 1,
            scope: SubscriptionScope::All,
            projects: Vec::new(),
            kinds: vec![
                AttentionKind::Decision,
                AttentionKind::People,
                AttentionKind::Stuck,
            ],
            reminder_days: None,
            only_new: false,
        }
    }

    pub fn of(subscription: &AttentionSubscription) -> Self {
        Self {
            id: Some(subscription.id.clone()),
            version: subscription.version,
            name: subscription.name.clone(),
            destination: subscription.destination,
            cadence: subscription.cadence,
            time: subscription.time.clone(),
            weekday: subscription.weekday.unwrap_or(1),
            scope: subscription.scope,
            projects: subscription.projects.clone(),
            kinds: subscription.kinds.clone(),
            reminder_days: subscription.reminder_days,
            only_new: subscription.only_new,
        }
    }
}

/// The kinds a user may include: form value, label and explanation.
pub(in super::super) const KINDS: &[(AttentionKind, &str, &str, &str)] = &[
    (
        AttentionKind::Decision,
        "decision",
        "Needs a decision",
        "Reviews, merges, questions and stopped work",
    ),
    (
        AttentionKind::People,
        "people",
        "From people",
        "New issues and PRs, replies on bot PRs and threads waiting for an answer",
    ),
    (
        AttentionKind::Stuck,
        "stuck",
        "Stuck",
        "Automatic retries and waits that have not recovered, and Renovate problems",
    ),
    (
        AttentionKind::System,
        "system",
        "System",
        "Instance problems, such as no worker for waiting work",
    ),
];

fn local(at: Timestamp, timezone: &str) -> String {
    let zone = time_zone(timezone).unwrap_or(TimeZone::UTC);
    at.as_jiff()
        .to_zoned_datetime(zone)
        .strftime("%a %b %-d, %H:%M %Z")
        .to_string()
}

/// Weekday names, ISO order (1 is Monday), in the plural used by "Weekly, Mondays at 09:00".
const WEEKDAYS: [&str; 7] = [
    "Mondays",
    "Tuesdays",
    "Wednesdays",
    "Thursdays",
    "Fridays",
    "Saturdays",
    "Sundays",
];

fn weekday_name(weekday: Option<u8>) -> Option<&'static str> {
    WEEKDAYS.get(usize::from(weekday?.checked_sub(1)?)).copied()
}

fn schedule_chip(subscription: &AttentionSubscription) -> String {
    match (subscription.cadence, weekday_name(subscription.weekday)) {
        (DigestCadence::Daily, _) => format!("Daily at {}", e(&subscription.time)),
        (DigestCadence::Weekly, Some(day)) => {
            format!("Weekly, {day} at {}", e(&subscription.time))
        }
        (DigestCadence::Immediate, _) => "Immediately".into(),
        (DigestCadence::Weekly, None) | (DigestCadence::Unknown, _) => "Unknown schedule".into(),
    }
}

/// How a subscription that lists only new items is marked on its card.
const ONLY_NEW_CHIP: &str = "Only new or changed";

fn reminder_text(days: u32) -> String {
    if days == 1 {
        "Reminder after 1 quiet day".into()
    } else {
        format!("Reminder after {days} quiet days")
    }
}

fn kinds_chip(kinds: &[AttentionKind]) -> String {
    let labels: Vec<&str> = KINDS
        .iter()
        .filter(|(kind, ..)| kinds.contains(kind))
        .map(|(_, _, label, _)| *label)
        .collect();
    labels.join(" · ")
}

fn scope_chip(subscription: &AttentionSubscription) -> String {
    let list = || {
        subscription
            .projects
            .iter()
            .map(|project| e(project))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match subscription.scope {
        SubscriptionScope::All => "All projects".into(),
        SubscriptionScope::Only => format!("Only {}", list()),
        SubscriptionScope::Except => format!("All except {}", list()),
        SubscriptionScope::Unknown => "Unknown scope".into(),
    }
}

/// When the subscription last delivered or tried to, and when it runs next.
fn status_line(
    subscription: &AttentionSubscription,
    latest: Option<&DigestBatch>,
    unavailable: Option<&str>,
    timezone: &str,
) -> String {
    let mut parts = Vec::new();
    match latest {
        Some(batch) => {
            let when = batch.finished_at.unwrap_or(batch.due_at);
            let at = time(&when, timezone);
            parts.push(match (batch.state, batch.note.as_deref()) {
                (DigestState::Sent, _) if batch.reminder => format!(
                    "Last reminder sent {at} ({} item{})",
                    batch.items,
                    if batch.items == 1 { "" } else { "s" },
                ),
                (DigestState::Sent, _) => format!(
                    "Last sent {at} ({} item{}, {} new)",
                    batch.items,
                    if batch.items == 1 { "" } else { "s" },
                    batch.new_items
                ),
                (DigestState::Cancelled, Some("Nothing new.")) => {
                    format!("Nothing new at the last run, {at}")
                }
                (DigestState::Cancelled, note) => {
                    format!("Last run cancelled {at}: {}", e(note.unwrap_or("")))
                }
                (DigestState::Pending, _) if batch.attempts > 0 => {
                    let retry = batch.next_attempt_at.map_or_else(String::new, |at| {
                        format!(", retrying {}", time(&at, timezone))
                    });
                    format!(
                        "Sending failed {} time{}{retry}",
                        batch.attempts,
                        if batch.attempts == 1 { "" } else { "s" }
                    )
                }
                (DigestState::Pending, _) => "Sending now".into(),
                (DigestState::Failed | DigestState::Unknown, _) => {
                    format!("Last digest failed {at}")
                }
            });
        }
        None => parts.push("No digest yet".into()),
    }
    if let Some(sent) = subscription.last_sent_at
        && !latest.is_some_and(|batch| batch.state == DigestState::Sent)
    {
        parts.push(format!("last sent {}", time(&sent, timezone)));
    }
    if !subscription.enabled {
        parts.push("Paused".into());
    } else if unavailable.is_some() {
        // The card says why on a line of its own.
    } else if let Some(next) = subscription.next_run_at {
        parts.push(format!(
            r#"Next <time datetime="{}">{}</time>"#,
            next.to_rfc3339(),
            e(&local(next, timezone))
        ));
    } else if subscription.cadence == DigestCadence::Immediate {
        parts.push("Sends when something new appears".into());
    }
    parts.join(" · ")
}

fn card(token: &Session, view: &NotificationsView, subscription: &AttentionSubscription) -> String {
    let latest = view
        .digests
        .iter()
        .find(|batch| batch.subscription_id == subscription.id);
    let unavailable = view.unavailable(subscription.destination);
    let not_sent = unavailable
        .map(|reason| {
            let hint = if view.destinations.available().is_empty() {
                ""
            } else {
                " Edit it to choose another destination."
            };
            format!(
                r#"<p class="subscription-error" role="status">{}Not sent: {reason}.{hint}</p>"#,
                icon("alert"),
            )
        })
        .unwrap_or_default();
    let error = subscription
        .last_error
        .as_deref()
        .filter(|_| latest.is_some_and(|batch| batch.state != DigestState::Sent))
        .map(|error| {
            format!(
                r#"<p class="subscription-error" role="status">{}{}</p>"#,
                icon("alert"),
                e(error)
            )
        })
        .unwrap_or_default();
    let hidden = format!(
        r#"{}<input type="hidden" name="id" value="{}"><input type="hidden" name="version" value="{}">"#,
        csrf(token),
        e(&subscription.id),
        subscription.version
    );
    let reminder = subscription
        .reminder_days
        .map(|days| {
            format!(
                r#"<span class="chip">{}{}</span>"#,
                icon("bell"),
                reminder_text(days)
            )
        })
        .unwrap_or_default();
    let test_result = view
        .test
        .as_ref()
        .filter(|(id, _)| *id == subscription.id)
        .map(|(_, outcome)| {
            format!(
                r#"<p class="subscription-test {}" role="status" tabindex="-1" data-focus>{}{}</p>"#,
                if outcome.sent { "sent" } else { "failed" },
                icon(if outcome.sent { "check" } else { "alert" }),
                e(&outcome.message)
            )
        })
        .unwrap_or_default();
    // A destination that cannot be used cannot be tested either; the card says why.
    let test = format!(
        r##"<form method="post" action="/account/notifications/test#subscription-{}">{}<input type="hidden" name="id" value="{}"><button class="button secondary" type="submit"{}>{}Send test</button></form>"##,
        e(&subscription.id),
        csrf(token),
        e(&subscription.id),
        if unavailable.is_some() {
            r#" disabled title="This subscription cannot be sent now""#
        } else {
            ""
        },
        icon("push"),
    );
    let only_new = if subscription.only_new {
        format!(
            r#"<span class="chip">{}{ONLY_NEW_CHIP}</span>"#,
            icon("star")
        )
    } else {
        String::new()
    };
    let (toggle, toggle_label, toggle_icon) = if subscription.enabled {
        ("pause", "Pause", "pause")
    } else {
        ("resume", "Resume", "play")
    };
    format!(
        r##"<article class="subscription-card{}" id="subscription-{}"><div class="subscription-main"><h3>{}{}</h3><div class="chip-list"><span class="chip">{}{}</span><span class="chip">{}{}</span>{reminder}<span class="chip">{}</span>{only_new}<span class="chip">{}{}</span></div><p class="subscription-status">{}</p>{not_sent}{error}{test_result}</div><div class="subscription-actions">{test}<a class="button secondary" href="/account?subscription={}#subscription-form">{}Edit</a><form method="post" action="/account/notifications/state#subscription-form">{hidden}<button class="button secondary" type="submit" name="action" value="{toggle}">{}{toggle_label}</button></form><form method="post" action="/account/notifications/state#delete-subscription" data-confirm="Delete the subscription “{}” and its delivery history?">{hidden}<button class="button ghost danger-text" type="submit" name="action" value="delete">Delete</button></form></div></article>"##,
        if subscription.enabled { "" } else { " paused" },
        e(&subscription.id),
        e(&subscription.name),
        if !subscription.enabled {
            r#" <span class="badge paused">Paused</span>"#
        } else if unavailable.is_some() {
            r#" <span class="badge failing">Not sent</span>"#
        } else {
            ""
        },
        icon(destination_icon(subscription.destination)),
        destination_label(subscription.destination),
        icon("clock"),
        schedule_chip(subscription),
        kinds_chip(&subscription.kinds),
        icon("project"),
        scope_chip(subscription),
        status_line(subscription, latest, unavailable, &token.access.timezone),
        url(&subscription.id),
        icon("edit"),
        icon(toggle_icon),
        e(&subscription.name),
    )
}

fn form(token: &Session, view: &NotificationsView, form: &SubscriptionForm) -> String {
    let error = view
        .error
        .as_deref()
        .map(|message| {
            format!(
                r#"<div class="form-error" role="alert" tabindex="-1" data-focus>{}</div>"#,
                e(message)
            )
        })
        .unwrap_or_default();
    let scope = |value: SubscriptionScope, label: &str| {
        format!(
            r#"<label class="choice"><input type="radio" name="scope" value="{}"{}> {label}</label>"#,
            match value {
                SubscriptionScope::Only => "only",
                SubscriptionScope::Except => "except",
                _ => "all",
            },
            if form.scope == value { " checked" } else { "" }
        )
    };
    let mut projects = String::new();
    // Listed projects the user can no longer read stay selectable so a save does not drop them
    // silently; the digest applies grants anyway.
    let mut names: Vec<&String> = view.projects.iter().collect();
    for listed in &form.projects {
        if !names.contains(&listed) {
            names.push(listed);
        }
    }
    for project in names {
        write!(
            projects,
            r#"<label class="choice"><input type="checkbox" name="project" value="{}"{}><span>{}</span></label>"#,
            e(project),
            if form.projects.contains(project) {
                " checked"
            } else {
                ""
            },
            e(project)
        )
        .unwrap();
    }
    if projects.is_empty() {
        projects = r#"<p class="field-help">You cannot read any project yet.</p>"#.into();
    }
    let checked = |cadence: DigestCadence| {
        if form.cadence == cadence {
            " checked"
        } else {
            ""
        }
    };
    let mut weekdays = String::new();
    for (index, day) in WEEKDAYS.iter().enumerate() {
        let value = index + 1;
        write!(
            weekdays,
            r#"<option value="{value}"{}>{day}</option>"#,
            if usize::from(form.weekday) == value {
                " selected"
            } else {
                ""
            }
        )
        .unwrap();
    }
    let time = e(&form.time);
    let when = format!(
        r#"<div class="when-options"><div class="when-row"><label class="choice when-choice"><input type="radio" name="cadence" value="daily"{}> Daily</label><span class="when-fields"><span class="when-field"><label class="when-at" for="subscription-time">at</label><input id="subscription-time" type="time" name="time" value="{time}" aria-label="Daily time"></span></span></div><div class="when-row when-row-weekly"><label class="choice when-choice"><input type="radio" name="cadence" value="weekly"{}> Weekly</label><span class="when-fields"><span class="when-field"><label class="when-at" for="subscription-weekday">on</label><select id="subscription-weekday" name="weekday" aria-label="Weekly day">{weekdays}</select></span><span class="when-field"><label class="when-at" for="subscription-weekly-time">at</label><input id="subscription-weekly-time" type="time" name="weekly_time" value="{time}" aria-label="Weekly time"></span></span></div><label class="choice when-choice"><input type="radio" name="cadence" value="immediate"{}> As soon as something new appears <span class="choice-help">Meant for “Needs a decision”, “From people” and “System”. Items that arrive within a few minutes share one message; at most one message every 30 minutes.</span></label></div>"#,
        checked(DigestCadence::Daily),
        checked(DigestCadence::Weekly),
        checked(DigestCadence::Immediate),
    );
    let mut reminders = format!(
        r#"<option value="off"{}>Off</option>"#,
        if form.reminder_days.is_none() {
            " selected"
        } else {
            ""
        }
    );
    for days in 1..=artidezi_orchestrator::digests::MAX_REMINDER_DAYS {
        write!(
            reminders,
            r#"<option value="{days}"{}>{}</option>"#,
            if form.reminder_days == Some(days) {
                " selected"
            } else {
                ""
            },
            if days == 1 {
                "After 1 quiet day".to_owned()
            } else {
                format!("After {days} quiet days")
            }
        )
        .unwrap();
    }
    let mut kinds = String::new();
    for (kind, value, label, help) in KINDS {
        if *kind == AttentionKind::System && !token.access.is_admin() {
            continue;
        }
        write!(
            kinds,
            r#"<label class="choice"><input type="checkbox" name="kind" value="{value}"{}> {label} <span class="choice-help">{help}</span></label>"#,
            if form.kinds.contains(kind) {
                " checked"
            } else {
                ""
            }
        )
        .unwrap();
    }
    let only_new = format!(
        r#"<label class="choice only-new-choice"><input type="checkbox" name="only_new" value="on"{}> List only what’s new or changed <span class="choice-help">Leave out items already sent that haven’t changed. Items already open when you turn this on or add projects or kinds aren’t sent; the Attention page lists everything open.</span></label>"#,
        if form.only_new { " checked" } else { "" }
    );
    let destinations = destination_choices(view, form);
    // Without a destination, saving cannot succeed: the form only explains.
    let save = if view.destinations.available().is_empty() {
        String::new()
    } else {
        format!(
            r#"<button class="button primary" type="submit">{}Save subscription</button>"#,
            icon("check")
        )
    };
    format!(
        r##"<form class="subscription-form" id="subscription-form" method="post" action="/account/notifications#subscription-form">{}<input type="hidden" name="id" value="{}"><input type="hidden" name="version" value="{}"><h3>{}</h3>{error}<label for="subscription-name">Name</label><input id="subscription-name" name="name" value="{}" maxlength="80" required>{destinations}<fieldset><legend>When</legend>{when}<p class="field-help">Times are in your time zone, {}. A missed run while ArtiDezi is down sends one late digest.</p></fieldset><fieldset><legend>Projects</legend><div class="choice-row">{}{}{}</div><div class="project-choices">{projects}</div><p class="field-help">Ticked projects apply to “Only…” and “All except…”.</p></fieldset><fieldset><legend>Include</legend>{kinds}{only_new}</fieldset><fieldset><legend>Reminders</legend><p class="field-help reminder-off" id="reminder-off">Off: a digest of only new or changed items does not send open items again.</p><div class="reminder-controls"><div class="when-row"><select id="subscription-reminder" name="reminder" aria-label="Reminders">{reminders}</select></div><p class="field-help reminder-help-neutral">Open items are sent again once this long has passed without a digest; daily and weekly digests send them with their next run. Not with “List only what’s new or changed”.</p><p class="field-help reminder-help-scheduled">Open items are sent again with the next scheduled digest once this long has passed without one.</p><p class="field-help reminder-help-immediate">Open items are sent again once this long has passed without a digest.</p><p class="field-help">Snoozed items are left out, and nothing is sent when nothing is open.</p></div></fieldset><div class="form-actions"><a class="button secondary" href="/account#notifications">Cancel</a>{save}</div></form>"##,
        csrf(token),
        e(form.id.as_deref().unwrap_or("")),
        form.version,
        if form.id.is_some() {
            "Edit subscription"
        } else {
            "New subscription"
        },
        e(&form.name),
        e(&token.access.timezone),
        scope(SubscriptionScope::All, "All my projects"),
        scope(SubscriptionScope::Only, "Only…"),
        scope(SubscriptionScope::Except, "All except…"),
    )
}

/// The "Send to" choice: the destinations set up for the account. A destination the subscription
/// used that went away is named but cannot be chosen again, and nothing is chosen for the user: a
/// subscription is never switched to another destination by itself.
fn destination_choices(view: &NotificationsView, form: &SubscriptionForm) -> String {
    let available = view.destinations.available();
    let gone = view
        .unavailable(form.destination)
        .filter(|_| form.id.is_some())
        .map(|reason| match form.destination {
            DigestDestination::Unknown => {
                "This subscription’s destination was saved by a newer version of ArtiDezi."
                    .to_owned()
            }
            destination => format!(
                "This subscription sends to {}, which is not available now: {reason}.",
                destination_label(destination)
            ),
        });
    if available.is_empty() {
        let text = match &gone {
            Some(was) => format!(
                "{was} No other destination is set up for your account, so it cannot be sent. The operator sets your email address or ntfy topic in the ArtiDezi configuration."
            ),
            None => "No destination is set up for your account. The operator sets your email address or ntfy topic in the ArtiDezi configuration.".into(),
        };
        return format!(
            r#"<fieldset><legend>Send to</legend><p class="field-help destination-gone" role="status">{}{text}</p></fieldset>"#,
            icon("alert")
        );
    }
    let note = gone
        .as_ref()
        .map(|was| {
            format!(
                r#"<p class="field-help destination-gone" id="destination-gone">{}{was} Choose where to send it.</p>"#,
                icon("alert")
            )
        })
        .unwrap_or_default();
    let mut choices = String::new();
    for destination in &available {
        let help = match destination {
            DigestDestination::Email => format!(
                "Full digest to {}",
                e(view.address.as_deref().unwrap_or(""))
            ),
            _ => format!(
                "Short push message to your topic {} on {}, listing up to {} items",
                topic_code(view.topic.as_deref().unwrap_or("")),
                e(view.ntfy_server.as_deref().unwrap_or("the ntfy server")),
                view.ntfy_max_items
            ),
        };
        let checked = gone.is_none() && (form.destination == *destination || available.len() == 1);
        write!(
            choices,
            r#"<label class="choice"><input type="radio" name="destination" value="{}"{}{}{}> <span class="destination-name">{}{}</span> <span class="choice-help">{help}</span></label>"#,
            match destination {
                DigestDestination::Ntfy => "ntfy",
                _ => "email",
            },
            if checked { " checked" } else { "" },
            if available.len() > 1 || gone.is_some() {
                " required"
            } else {
                ""
            },
            if gone.is_some() {
                r#" aria-describedby="destination-gone""#
            } else {
                ""
            },
            icon(destination_icon(*destination)),
            destination_label(*destination),
        )
        .unwrap();
    }
    format!(
        r#"<fieldset><legend>Send to</legend>{note}<div class="destination-choices">{choices}</div></fieldset>"#
    )
}

fn confirm_delete(token: &Session, subscription: &AttentionSubscription) -> String {
    format!(
        r#"<div class="task-attention" id="delete-subscription" role="alert"><h2 tabindex="-1" data-focus>Delete “{}”?</h2><p>Its delivery history goes with it.</p><form method="post" action="/account/notifications/state#subscription-form">{}<input type="hidden" name="id" value="{}"><input type="hidden" name="version" value="{}"><input type="hidden" name="confirmed" value="true"><button class="button danger" type="submit" name="action" value="delete">Delete subscription</button> <a class="button secondary" href="/account#notifications">Cancel</a></form></div>"#,
        e(&subscription.name),
        csrf(token),
        e(&subscription.id),
        subscription.version
    )
}

pub(in super::super) fn section(token: &Session, view: &NotificationsView) -> String {
    let can_add = !view.destinations.available().is_empty()
        && view.form.is_none()
        && view.subscriptions.len() < artidezi_orchestrator::digests::MAX_SUBSCRIPTIONS_PER_USER;
    let add = if can_add && !view.subscriptions.is_empty() {
        format!(
            r##"<a class="button secondary" href="/account?subscription=new#subscription-form">{}Add subscription</a>"##,
            icon("plus")
        )
    } else {
        String::new()
    };
    let mut body = format!(
        r#"<section class="panel" id="notifications"><header class="card-header notifications-header"><h2>Notifications</h2><div class="notifications-actions"><a class="button secondary" href="/account/coverage">{}What can I stop watching?</a>{add}</div></header>"#,
        icon("eye")
    );
    body.push_str(&intro(view));
    let confirming = view
        .confirm_delete
        .as_ref()
        .and_then(|id| view.subscriptions.iter().find(|s| &s.id == id));
    if let Some(subscription) = confirming {
        body.push_str(&confirm_delete(token, subscription));
    }
    if view.subscriptions.is_empty() && view.form.is_none() && can_add {
        write!(
            body,
            r##"<div class="empty-state subscriptions-empty"><h3>No digests yet</h3><p>A daily digest is a good start: decisions and stuck items from all your projects, once a day, and only when something is new.</p><a class="button soft" href="/account?subscription=new#subscription-form">{}Add a daily digest</a></div>"##,
            icon("plus")
        )
        .unwrap();
    }
    if !view.subscriptions.is_empty() {
        body.push_str(r#"<div class="subscription-list">"#);
        for subscription in &view.subscriptions {
            body.push_str(&card(token, view, subscription));
        }
        body.push_str("</div>");
    }
    if let Some(values) = &view.form {
        body.push_str(&form(token, view, values));
    } else if let Some(error) = &view.error {
        // Takes the form's place and ID, so forms that post here land on it without JavaScript.
        // A Delete form posts to `#delete-subscription`; without a confirmation on the page, that
        // anchor marks this error instead.
        if confirming.is_none() {
            body.push_str(r#"<span id="delete-subscription"></span>"#);
        }
        write!(
            body,
            r#"<div class="form-error" id="subscription-form" role="alert" tabindex="-1" data-focus>{}</div>"#,
            e(error)
        )
        .unwrap();
    }
    body.push_str("</section>");
    body
}

/// The section's opening line: where digests go, or why they cannot go anywhere.
fn intro(view: &NotificationsView) -> String {
    let ntfy_enabled = view.ntfy_server.is_some();
    if !view.email_enabled && !ntfy_enabled {
        return r#"<p class="muted">Digests are not set up on this instance. The operator enables them by configuring an SMTP server for email or an ntfy server for push messages, and each account’s email address or ntfy topic.</p>"#.into();
    }
    let mut to = Vec::new();
    if view.destinations.email.is_none() {
        to.push(format!(
            "by email to <strong>{}</strong>",
            e(view.address.as_deref().unwrap_or(""))
        ));
    }
    if view.destinations.ntfy.is_none() {
        to.push(format!(
            "by ntfy to your topic {} on <strong>{}</strong>",
            topic_code(view.topic.as_deref().unwrap_or("")),
            e(view.ntfy_server.as_deref().unwrap_or(""))
        ));
    }
    if to.is_empty() {
        let (by, missing) = match (view.email_enabled, ntfy_enabled) {
            (true, true) => ("email or ntfy", "email address or ntfy topic"),
            (true, false) => ("email", "email address"),
            _ => ("ntfy", "ntfy topic"),
        };
        return format!(
            r#"<p class="muted">Digests of what needs a person are sent by {by}, but your account has no {missing}. The operator must set one for your account in the ArtiDezi configuration.</p>"#
        );
    }
    format!(
        r#"<p class="muted notifications-intro">Digests of what needs a person, sent {} (set by the operator). A digest is sent only when something is new, unless you turn on reminders for items still open.</p>"#,
        to.join(" or ")
    )
}

/// A short line about the user's digests for the Attention page, if they have any.
pub(in super::super) fn attention_note(
    token: &Session,
    subscriptions: &[AttentionSubscription],
    digests: &[DigestBatch],
    destinations: &DestinationStatus,
) -> String {
    let active: Vec<_> = subscriptions.iter().filter(|s| s.enabled).collect();
    if active.is_empty() {
        return String::new();
    }
    let unsendable: Vec<(&AttentionSubscription, &'static str)> = active
        .iter()
        .filter_map(|subscription| {
            destinations
                .unavailable(subscription.destination)
                .map(|reason| (*subscription, reason.reason()))
        })
        .collect();
    if let Some((subscription, reason)) = unsendable.first() {
        let text = if unsendable.len() == active.len()
            && unsendable.iter().all(|(_, other)| other == reason)
        {
            format!("Digests are not sent: {reason}.")
        } else {
            format!(
                "Your digest “{}” is not sent: {reason}.",
                e(&subscription.name)
            )
        };
        return format!(
            r##"<p class="digest-note failing" role="status">{}{text} <a class="text-link" href="/account#notifications">Notifications</a></p>"##,
            icon("alert"),
        );
    }
    let failing = active.iter().find(|subscription| {
        digests
            .iter()
            .find(|batch| batch.subscription_id == subscription.id)
            .is_some_and(|batch| {
                batch.state == DigestState::Failed
                    || (batch.state == DigestState::Pending && batch.attempts > 0)
            })
    });
    if let Some(subscription) = failing {
        return format!(
            r##"<p class="digest-note failing" role="status">{}Your digest “{}” could not be sent: {}. <a class="text-link" href="/account#notifications">Check notifications</a>.</p>"##,
            icon("alert"),
            e(&subscription.name),
            e(subscription
                .last_error
                .as_deref()
                .unwrap_or("the server did not accept it"))
        );
    }
    let timezone = &token.access.timezone;
    let last = active.iter().filter_map(|s| s.last_sent_at).max();
    let next = active.iter().filter_map(|s| s.next_run_at).min();
    let mut parts = Vec::new();
    if let Some(last) = last {
        parts.push(format!("last sent {}", time(&last, timezone)));
    }
    if let Some(next) = next {
        parts.push(format!("next {}", e(&local(next, timezone))));
    }
    if parts.is_empty() {
        return String::new();
    }
    format!(
        r##"<p class="digest-note muted">Digests: {}. Snoozed items are left out. <a class="text-link" href="/account#notifications">Notifications</a></p>"##,
        parts.join(", ")
    )
}
