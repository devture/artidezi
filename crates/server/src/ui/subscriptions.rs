// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
// SPDX-License-Identifier: Apache-2.0

//! Self-service digest subscriptions on the Account page. Destinations stay in configuration.

use artidezi_orchestrator::digests::{self, MAX_SUBSCRIPTIONS_PER_USER};

use super::render::{KINDS, NotificationsView, SubscriptionForm, TestOutcome};
use super::*;

/// The longest subscription name, in characters.
const NAME_LIMIT: usize = 80;
/// The most projects one subscription may list.
const PROJECT_LIMIT: usize = 200;

/// Loads what the Notifications section needs. `form` and `error` come from the request.
pub(super) fn view(
    o: &artidezi_orchestrator::state::StateAccess,
    access: &Access,
    form: Option<SubscriptionForm>,
    error: Option<String>,
) -> Result<NotificationsView, ApiError> {
    let notifications = o.config.instance.notifications.as_ref();
    let mut projects: Vec<String> = o
        .config
        .projects
        .keys()
        .filter(|project| access.can_read(project))
        .cloned()
        .collect();
    projects.sort();
    Ok(NotificationsView {
        email_enabled: notifications.is_some_and(|n| n.email.is_some()),
        ntfy_server: notifications
            .and_then(|n| n.ntfy.as_ref())
            .map(|ntfy| ntfy_server_name(&ntfy.base_url)),
        ntfy_max_items: notifications
            .and_then(|n| n.ntfy.as_ref())
            .map_or(0, |ntfy| ntfy.max_items_per_message),
        address: digests::email_address(&o.config, &access.id).map(str::to_owned),
        topic: digests::ntfy_topic(&o.config, &access.id).map(str::to_owned),
        destinations: digests::DestinationStatus::of(&o.config, &access.id),
        subscriptions: o.db.list_attention_subscriptions(Some(&access.id))?,
        digests: o.db.list_attention_digests(&access.id, 100)?,
        projects,
        form,
        error,
        confirm_delete: None,
        test: None,
    })
}

/// The ntfy server as users know it: its host, and path if any, without the scheme.
fn ntfy_server_name(base_url: &str) -> String {
    let rest = base_url
        .split_once("://")
        .map_or(base_url, |(_, rest)| rest)
        .trim_end_matches('/');
    rest.to_owned()
}

/// Validates submitted values into settings, or explains what to fix.
pub(super) fn parse(
    fields: &[(String, String)],
    access: &Access,
    config: &Config,
) -> (SubscriptionForm, Result<SubscriptionSettings, String>) {
    let one = |name: &str| {
        fields
            .iter()
            .find(|(key, _)| key == name)
            .map_or("", |(_, value)| value.as_str())
    };
    let all = |name: &str| -> Vec<&str> {
        fields
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .collect()
    };
    let scope = match one("scope") {
        "only" => SubscriptionScope::Only,
        "except" => SubscriptionScope::Except,
        _ => SubscriptionScope::All,
    };
    let mut projects: Vec<String> = Vec::new();
    for project in all("project") {
        if !projects.iter().any(|known| known == project) {
            projects.push(project.to_owned());
        }
    }
    let kinds: Vec<AttentionKind> = KINDS
        .iter()
        .filter(|(_, value, ..)| all("kind").contains(value))
        .map(|(kind, ..)| *kind)
        .collect();
    let cadence = match one("cadence") {
        "daily" => Some(DigestCadence::Daily),
        "weekly" => Some(DigestCadence::Weekly),
        "immediate" => Some(DigestCadence::Immediate),
        _ => None,
    };
    // Each choice has its own time field; the form shows the chosen one's value in both.
    let time = match cadence {
        Some(DigestCadence::Weekly) => one("weekly_time"),
        _ => one("time"),
    };
    let weekday = one("weekday")
        .parse::<u8>()
        .ok()
        .filter(|day| (1..=7).contains(day));
    let reminder = match one("reminder") {
        "" | "off" => Ok(None),
        days => days
            .parse::<u32>()
            .ok()
            .filter(|days| (1..=digests::MAX_REMINDER_DAYS).contains(days))
            .map(Some)
            .ok_or(()),
    };
    let only_new = one("only_new") == "on";
    // Reminders resend what is open, which a digest of only new items leaves to the Attention
    // page: the form hides them, and a value posted anyway is dropped.
    let reminder = if only_new { Ok(None) } else { reminder };
    let id = Some(one("id").to_owned()).filter(|id| !id.is_empty());
    // New subscriptions from forms before destinations existed post none: they meant email. An
    // edit must say, so that it never moves a subscription to email by itself.
    let destination = match one("destination") {
        "" if id.is_none() => Some(DigestDestination::Email),
        "email" => Some(DigestDestination::Email),
        "ntfy" => Some(DigestDestination::Ntfy),
        _ => None,
    };
    let available = digests::DestinationStatus::of(config, &access.id).available();
    let form = SubscriptionForm {
        id,
        version: one("version").parse().unwrap_or(0),
        name: one("name").trim().to_owned(),
        destination: destination.unwrap_or(DigestDestination::Email),
        cadence: cadence.unwrap_or(DigestCadence::Daily),
        time: time.trim().to_owned(),
        weekday: weekday.unwrap_or(1),
        scope,
        projects: projects.clone(),
        kinds: kinds.clone(),
        reminder_days: reminder.ok().flatten(),
        only_new,
    };
    let check = || -> Result<SubscriptionSettings, String> {
        let name = &form.name;
        if name.is_empty()
            || name.chars().count() > NAME_LIMIT
            || name.chars().any(char::is_control)
        {
            return Err(format!("Enter a name of 1 to {NAME_LIMIT} characters."));
        }
        let Some(destination) = destination.filter(|chosen| available.contains(chosen)) else {
            return Err(if available.is_empty() {
                "No destination is set up for your account.".into()
            } else {
                "Choose where the digest is sent: a destination set up for your account.".into()
            });
        };
        let Some(cadence) = cadence else {
            return Err("Choose when the digest is sent.".into());
        };
        let time = match (cadence, digests::parse_time(&form.time)) {
            (_, Some(time)) => time.strftime("%H:%M").to_string(),
            // Kept for a later switch back to a scheduled digest.
            (DigestCadence::Immediate, None) => SubscriptionForm::daily().time,
            (_, None) => return Err("Enter a time of day, such as 09:00.".into()),
        };
        let weekday = match (cadence, weekday) {
            (DigestCadence::Weekly, None) => return Err("Choose a day of the week.".into()),
            (DigestCadence::Weekly, day) => day,
            _ => None,
        };
        let Ok(reminder_days) = reminder else {
            return Err(format!(
                "Choose a reminder after 1 to {} quiet days, or Off.",
                digests::MAX_REMINDER_DAYS
            ));
        };
        if !["decision", "people", "stuck", "system"]
            .iter()
            .any(|value| all("kind").contains(value))
            || kinds.is_empty()
        {
            return Err("Include at least one kind of item.".into());
        }
        if kinds.contains(&AttentionKind::System) && !access.is_admin() {
            return Err("System items are for instance administrators.".into());
        }
        let projects = if scope == SubscriptionScope::All {
            Vec::new()
        } else {
            if projects.is_empty() {
                return Err("Tick at least one project for “Only…” or “All except…”.".into());
            }
            if projects.len() > PROJECT_LIMIT {
                return Err(format!("List at most {PROJECT_LIMIT} projects."));
            }
            if projects
                .iter()
                .any(|project| !config.projects.contains_key(project) || !access.can_read(project))
            {
                return Err("Choose only projects you can read.".into());
            }
            projects.clone()
        };
        Ok(SubscriptionSettings {
            name: name.clone(),
            destination,
            cadence,
            time,
            weekday,
            scope,
            projects,
            kinds: kinds.clone(),
            reminder_days,
            only_new,
        })
    };
    let settings = check();
    (form, settings)
}

const CHANGED: &str =
    "This subscription changed or was deleted in another window. Reload the page and try again.";

/// Creates or updates a subscription from the add/edit form.
pub(super) async fn save(
    State(state): State<UiState>,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> Result<Response, UiError> {
    let csrf = fields
        .iter()
        .find(|(key, _)| key == "csrf")
        .map_or("", |(_, value)| value.as_str());
    let session = require_form(&state, &headers, csrf).await?;
    let prior = session.access.clone();
    let outcome = with_state(&state.api, move |o| {
        let access = fresh_db_access(&o.db, &prior)?;
        let (mut form, settings) = parse(&fields, &access, &o.config);
        let settings = match settings {
            Ok(settings) => settings,
            Err(error) => {
                // An edit without a destination shows the one it has, not a default.
                if let Some(id) = &form.id
                    && !fields.iter().any(|(key, _)| key == "destination")
                    && let Some(stored) =
                        o.db.get_attention_subscription(id)?
                            .filter(|s| s.user_id == access.id)
                {
                    form.destination = stored.destination;
                }
                return Ok(Err(view(o, &access, Some(form), Some(error))?));
            }
        };
        let now = Timestamp::now();
        let next = digests::next_run((&settings).into(), true, &access.timezone, now);
        let saved = match &form.id {
            None => {
                let next_enabled = (next, Some(access.timezone.as_str()));
                let baseline = digests::baseline_now(&o.db, &access.id, &settings, None, now)?;
                let created = o.db.create_attention_subscription(
                    &access.id,
                    &settings,
                    next_enabled,
                    MAX_SUBSCRIPTIONS_PER_USER,
                    &baseline,
                    now,
                )?;
                if created.is_none() {
                    let error =
                        format!("You can have at most {MAX_SUBSCRIPTIONS_PER_USER} subscriptions.");
                    return Ok(Err(view(o, &access, Some(form), Some(error))?));
                }
                true
            }
            Some(id) => {
                // The baseline depends on what the stored version included, so it must be the
                // version the form was loaded from; the update checks that again.
                let stored =
                    o.db.get_attention_subscription(id)?
                        .filter(|s| s.user_id == access.id && s.version == form.version);
                match stored {
                    None => false,
                    Some(stored) => {
                        let next = next.filter(|_| stored.enabled);
                        let baseline = digests::baseline_now(
                            &o.db,
                            &access.id,
                            &settings,
                            Some(&stored),
                            now,
                        )?;
                        o.db.update_attention_subscription(
                            &access.id,
                            id,
                            form.version,
                            &settings,
                            (next, Some(access.timezone.as_str())),
                            &baseline,
                            now,
                        )?
                    }
                }
            }
        };
        if !saved {
            return Ok(Err(view(o, &access, None, Some(CHANGED.into()))?));
        }
        Ok(Ok(()))
    })
    .await?;
    match outcome {
        Ok(()) => Ok(Redirect::to("/account#notifications").into_response()),
        Err(view) => {
            let page = render::account(&session.access, &session, None, None, &view);
            Ok((StatusCode::BAD_REQUEST, Html(page)).into_response())
        }
    }
}

#[derive(Deserialize)]
pub(super) struct StateForm {
    csrf: String,
    id: String,
    version: i64,
    action: String,
    #[serde(default)]
    confirmed: bool,
}

/// Pauses, resumes or deletes a subscription.
pub(super) async fn change_state(
    State(state): State<UiState>,
    headers: HeaderMap,
    Form(form): Form<StateForm>,
) -> Result<Response, UiError> {
    let session = require_form(&state, &headers, &form.csrf).await?;
    let prior = session.access.clone();
    let outcome = with_state(&state.api, move |o| {
        let access = fresh_db_access(&o.db, &prior)?;
        let now = Timestamp::now();
        let Some(subscription) =
            o.db.get_attention_subscription(&form.id)?
                .filter(|s| s.user_id == access.id)
        else {
            return Ok(Err(view(o, &access, None, Some(CHANGED.into()))?));
        };
        let changed = match form.action.as_str() {
            "pause" | "resume" => {
                let enabled = form.action == "resume";
                let next =
                    digests::next_run((&subscription).into(), enabled, &access.timezone, now);
                o.db.set_attention_subscription_enabled(
                    &access.id,
                    &form.id,
                    form.version,
                    enabled,
                    (next, Some(access.timezone.as_str())),
                    now,
                )?
            }
            "delete" if form.confirmed => {
                o.db.delete_attention_subscription(&access.id, &form.id, form.version)?
            }
            "delete" => {
                let mut confirm = view(o, &access, None, None)?;
                confirm.confirm_delete = Some(subscription.id);
                return Ok(Err(confirm));
            }
            _ => return Err(ApiError::bad_request("Unknown action.")),
        };
        if !changed {
            return Ok(Err(view(o, &access, None, Some(CHANGED.into()))?));
        }
        Ok(Ok(()))
    })
    .await?;
    match outcome {
        Ok(()) => Ok(Redirect::to("/account#notifications").into_response()),
        Err(view) => {
            let status = if view.confirm_delete.is_some() {
                StatusCode::OK
            } else {
                StatusCode::CONFLICT
            };
            let page = render::account(&session.access, &session, None, None, &view);
            Ok((status, Html(page)).into_response())
        }
    }
}

/// One test digest per subscription in this period, sent or not.
const TEST_INTERVAL: Duration = Duration::from_secs(60);
/// Builds of a test before it is given up as changing too often.
const TEST_ROUNDS: usize = 3;

#[derive(Deserialize)]
pub(super) struct TestForm {
    csrf: String,
    id: String,
}

/// Sends a test of a subscription's digest to its destination right away and shows the outcome on
/// its card. The test changes nothing: no batch, delivery record, schedule, rate limit or error.
pub(super) async fn send_test(
    State(state): State<UiState>,
    headers: HeaderMap,
    Form(form): Form<TestForm>,
) -> Result<Response, UiError> {
    let session = require_form(&state, &headers, &form.csrf).await?;
    let failed = |message: String| {
        Some(TestOutcome {
            sent: false,
            message,
        })
    };
    let mut access = session.access.clone();
    let mut limited = None;
    let mut result = (StatusCode::CONFLICT, None);
    // Like a batch, a test is built from one snapshot and sent only if the subscription and the
    // account (and so its grants) are unchanged right before sending; otherwise it is built again.
    for _ in 0..TEST_ROUNDS {
        let prior = access.clone();
        let id = form.id.clone();
        let (fresh, built) = with_state(&state.api, move |o| {
            let access = fresh_db_access(&o.db, &prior)?;
            let built = digests::test_digest(&o.db, &o.config, &access.id, &id, Timestamp::now())?;
            Ok((access, built))
        })
        .await?;
        access = fresh;
        let test = match built {
            Err(digests::TestRefused::NotFound) => break,
            Err(digests::TestRefused::AccountDisabled) => {
                return Err(
                    ApiError::new(StatusCode::FORBIDDEN, "The account is disabled.").into(),
                );
            }
            Err(digests::TestRefused::Unavailable(reason)) => {
                result = (
                    StatusCode::CONFLICT,
                    failed(format!("Cannot send a test: {}.", reason.reason())),
                );
                break;
            }
            Ok(test) => test,
        };
        let limited = *limited.get_or_insert_with(|| {
            let mut browser = state.browser.lock().unwrap_or_else(|p| p.into_inner());
            let now = Instant::now();
            browser
                .test_digests
                .retain(|_, at| now.duration_since(*at) < TEST_INTERVAL);
            if browser.test_digests.contains_key(&form.id) {
                true
            } else {
                browser.test_digests.insert(form.id.clone(), now);
                false
            }
        });
        let Some(transport) = state.config.transport.clone().filter(|_| !limited) else {
            result = if limited {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    failed(
                        "A test was tried less than a minute ago. Wait a minute before trying again."
                            .into(),
                    ),
                )
            } else {
                (
                    StatusCode::CONFLICT,
                    failed("Cannot send a test: digests are not set up on this instance.".into()),
                )
            };
            break;
        };
        let (user_id, id) = (access.id.clone(), form.id.clone());
        let destination = test.destination.clone();
        // The final check and the send run in one blocking task, as for scheduled digests: the
        // server is contacted right after the check, without holding the database lock.
        let sent = with_state(&state.api, move |o| {
            Ok(digests::send_test(
                &o.db,
                &user_id,
                &id,
                &test,
                transport.as_ref(),
            )?)
        })
        .await?;
        let Some(sent) = sent else {
            continue;
        };
        result = match sent {
            Ok(()) => (
                StatusCode::OK,
                Some(TestOutcome {
                    sent: true,
                    message: format!(
                        "Test sent to {}. It changes nothing: the next digest is sent as usual.",
                        test_destination(&destination)
                    ),
                }),
            ),
            Err(error) => {
                let message: String = error.message.chars().take(300).collect();
                tracing::warn!(subscription = %form.id, "test digest failed: {message}");
                (
                    StatusCode::BAD_GATEWAY,
                    failed(format!("The test could not be sent: {message}")),
                )
            }
        };
        break;
    }
    let (status, outcome) = result;
    let id = form.id;
    let view = with_state(&state.api, move |o| {
        let mut view = view(
            o,
            &access,
            None,
            outcome.is_none().then(|| CHANGED.to_owned()),
        )?;
        view.test = outcome.map(|outcome| (id, outcome));
        Ok(view)
    })
    .await?;
    let page = render::account(&session.access, &session, None, None, &view);
    Ok((status, Html(page)).into_response())
}

/// Where a test went, as the user knows it: the address, or the topic.
fn test_destination(destination: &str) -> String {
    match destination.strip_prefix("ntfy:") {
        Some(topic) => format!("your ntfy topic {topic}"),
        None => destination.to_owned(),
    }
}
