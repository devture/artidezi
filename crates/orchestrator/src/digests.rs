// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Attention digests: scheduled messages listing what needs a person.
//!
//! A subscription's digest is sent only when at least one included item is new to it: never
//! delivered to this subscription, or delivered at an older revision. It then lists everything
//! still open in its scope, or, for a subscription that lists only what is new or changed, just
//! the new items and how many more are open. Daily and weekly digests are built at their
//! scheduled time; immediate ones soon after something new appears. An optional reminder lists
//! what stays open, without anything new, every few days. Content is rebuilt from current state before every attempt, so grants,
//! accounts, subscriptions, addresses, snoozes and resolutions are always checked again. Delivery
//! reads only the database and the configuration, never the forge, and does not depend on the
//! automatic-work pause. Callers run it outside the serialized controller operation; the mail
//! or ntfy server is contacted without holding the database lock.
//!
//! Each subscription chooses its destination, email or ntfy; the address and topic are the
//! account's, from configuration. Both share scheduling, coalescing, rate limits, reminders,
//! retries and failure records: only the rendering and the transport differ.

pub mod ntfy;
pub mod push;
mod render;
pub mod smtp;

use std::collections::{BTreeMap, HashMap};

use artidezi_config::Config;
use artidezi_contract::time::{SignedDuration, Timestamp};
use artidezi_store::Db;
use artidezi_store::db::{DigestClaim, DigestSnapshot, UiUser};
use artidezi_store::model::*;
use jiff::tz::TimeZone;

pub use push::NtfyMessage;
pub use render::{DigestEmail, render};

use crate::Result;

/// Subscriptions one user may have.
pub const MAX_SUBSCRIPTIONS_PER_USER: usize = 20;
/// Attempts of one batch before it fails for good.
pub const MAX_ATTEMPTS: u32 = 5;
/// Waits before the second, third, fourth and fifth attempt.
const RETRY_DELAYS_SECONDS: [i64; 4] = [60, 300, 1_800, 3_600];
/// An immediate digest waits this long after it sees something new, so items arriving together
/// share one message.
pub const IMMEDIATE_COALESCE_SECONDS: i64 = 300;
/// An immediate subscription sends at most one message in this period.
pub const IMMEDIATE_INTERVAL_SECONDS: i64 = 1_800;
/// The longest reminder interval, in days.
pub const MAX_REMINDER_DAYS: u32 = 30;
const DAY_SECONDS: i64 = 86_400;
/// A scheduled run reminds when the interval has passed but for this much, so a reminder every
/// day is not pushed to the next day by sending delays, daylight saving or a late digest.
const REMINDER_SLACK_SECONDS: i64 = 12 * 3_600;

/// A failed hand-over to the mail or ntfy server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendError {
    pub message: String,
    /// The server refused for good (a 5xx SMTP reply, or an HTTP refusal other than a rate limit,
    /// timeout or server error): retrying would not help.
    pub permanent: bool,
}

/// A rendered digest for its destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DigestMessage {
    Email(Box<DigestEmail>),
    Ntfy(Box<NtfyMessage>),
}

/// Hands a message to the server of its destination. `Ok` means the server accepted it.
pub trait Transport: Send + Sync {
    fn send(&self, message: &DigestMessage) -> std::result::Result<(), SendError>;
}

/// The configured transports, each used for the messages of its destination.
#[derive(Default)]
pub struct Transports {
    pub email: Option<Box<dyn Transport>>,
    pub ntfy: Option<Box<dyn Transport>>,
}

impl Transports {
    /// Whether any destination can be sent to.
    pub fn is_empty(&self) -> bool {
        self.email.is_none() && self.ntfy.is_none()
    }
}

impl Transport for Transports {
    fn send(&self, message: &DigestMessage) -> std::result::Result<(), SendError> {
        let (transport, name) = match message {
            DigestMessage::Email(_) => (&self.email, "email"),
            DigestMessage::Ntfy(_) => (&self.ntfy, "ntfy"),
        };
        match transport {
            Some(transport) => transport.send(message),
            None => Err(SendError {
                message: format!("{name} is not set up on this instance"),
                permanent: true,
            }),
        }
    }
}

/// The bundled time zone database, so names do not depend on the host's tzdata.
pub fn time_zone(name: &str) -> Option<TimeZone> {
    static DB: std::sync::LazyLock<jiff::tz::TimeZoneDatabase> =
        std::sync::LazyLock::new(jiff::tz::TimeZoneDatabase::bundled);
    DB.get(name)
        .ok()
        .filter(|zone| zone.iana_name() == Some(name))
}

/// Parses a local time of day, `HH:MM`.
pub fn parse_time(text: &str) -> Option<jiff::civil::Time> {
    let (hour, minute) = text.split_once(':')?;
    if hour.len() != 2 || minute.len() != 2 {
        return None;
    }
    jiff::civil::Time::new(hour.parse().ok()?, minute.parse().ok()?, 0, 0).ok()
}

/// The first run strictly after `after` at `time` in `timezone` on a day that `on` accepts,
/// looking at most `days` days ahead.
///
/// Daylight-saving changes: a time skipped by a forward change runs that day as many minutes after
/// the gap as it would have been into it (02:30 becomes 03:30); a time that occurs twice runs at
/// its first occurrence.
fn next_local_run(
    time: &str,
    timezone: &str,
    after: Timestamp,
    days: usize,
    on: impl Fn(jiff::civil::Date) -> bool,
) -> Option<Timestamp> {
    let time = parse_time(time)?;
    let zone = time_zone(timezone)?;
    let mut date = after.as_jiff().to_zoned_datetime(zone.clone()).date();
    for _ in 0..days {
        if on(date) {
            // `to_zoned_datetime` resolves gaps and folds compatibly, as documented above.
            let at = date
                .to_datetime(time)
                .to_zoned_datetime(zone.clone())
                .ok()?
                .timestamp();
            if at > after.as_jiff() {
                return Some(at.into());
            }
        }
        date = date.tomorrow().ok()?;
    }
    None
}

/// The first daily run strictly after `after`, at `time` in `timezone`; see [`next_local_run`]
/// for daylight-saving changes.
pub fn next_daily_run(time: &str, timezone: &str, after: Timestamp) -> Option<Timestamp> {
    next_local_run(time, timezone, after, 3, |_| true)
}

/// The first weekly run strictly after `after`, on ISO `weekday` (1 is Monday) at `time` in
/// `timezone`; see [`next_local_run`] for daylight-saving changes.
pub fn next_weekly_run(
    weekday: u8,
    time: &str,
    timezone: &str,
    after: Timestamp,
) -> Option<Timestamp> {
    let weekday = jiff::civil::Weekday::from_monday_one_offset(i8::try_from(weekday).ok()?).ok()?;
    next_local_run(time, timezone, after, 9, |date| date.weekday() == weekday)
}

/// When a subscription runs: its cadence with the time and weekday that apply to it.
#[derive(Clone, Copy, Debug)]
pub struct Schedule<'a> {
    pub cadence: DigestCadence,
    pub weekday: Option<u8>,
    pub time: &'a str,
}

impl<'a> From<&'a AttentionSubscription> for Schedule<'a> {
    fn from(subscription: &'a AttentionSubscription) -> Self {
        Self {
            cadence: subscription.cadence,
            weekday: subscription.weekday,
            time: &subscription.time,
        }
    }
}

impl<'a> From<&'a SubscriptionSettings> for Schedule<'a> {
    fn from(settings: &'a SubscriptionSettings) -> Self {
        Self {
            cadence: settings.cadence,
            weekday: settings.weekday,
            time: &settings.time,
        }
    }
}

/// The first scheduled run strictly after `after`. Immediate subscriptions have none: they run
/// when something new appears.
pub fn next_scheduled_run(
    schedule: Schedule<'_>,
    timezone: &str,
    after: Timestamp,
) -> Option<Timestamp> {
    match schedule.cadence {
        DigestCadence::Daily => next_daily_run(schedule.time, timezone, after),
        DigestCadence::Weekly => next_weekly_run(schedule.weekday?, schedule.time, timezone, after),
        DigestCadence::Immediate | DigestCadence::Unknown => None,
    }
}

/// The next run of a subscription for a user's time zone; none while it is paused, and none for
/// an immediate subscription until something new appears.
pub fn next_run(
    schedule: Schedule<'_>,
    enabled: bool,
    timezone: &str,
    now: Timestamp,
) -> Option<Timestamp> {
    enabled
        .then(|| next_scheduled_run(schedule, timezone, now))
        .flatten()
}

/// Whether a digest built for a run at `at` reminds about open items: the subscription has
/// reminders and its last accepted digest is at least the interval old. Scheduled runs allow some
/// slack, so a run at the usual time counts even if the last digest went out a little later.
pub fn reminder_due(subscription: &AttentionSubscription, at: Timestamp) -> bool {
    let (Some(days), Some(last)) = (subscription.reminder_days, subscription.last_sent_at) else {
        return false;
    };
    // Saved without reminders; this guards a combination stored by other means.
    if subscription.only_new {
        return false;
    }
    let slack = match subscription.cadence {
        DigestCadence::Immediate => 0,
        _ => REMINDER_SLACK_SECONDS,
    };
    last + SignedDuration::from_secs(i64::from(days) * DAY_SECONDS - slack) <= at
}

/// Whether a user may see an item at all, as on the Attention page.
pub fn visible(user: &UiUser, item: &AttentionItem) -> bool {
    match (&item.project, item.kind) {
        (_, AttentionKind::System) | (None, _) => user.instance_admin,
        (Some(project), _) => user.can_read(project),
    }
}

/// What a digest lists, in the order it is shown.
#[derive(Debug, Default)]
pub struct Selection<'a> {
    /// Listed items with whether each is new, at most the message cap.
    pub listed: Vec<(&'a AttentionItem, bool)>,
    /// Included items not listed: beyond the cap and, when only new items are listed, the
    /// unchanged ones.
    pub more: usize,
    /// Only new items are listed and counted; the rest stay on the Attention page.
    pub only_new: bool,
    /// Included items per kind, listed or not; only the new ones when only new items are listed.
    pub decisions: usize,
    pub people: usize,
    pub stuck: usize,
    pub system: usize,
    /// Included items that are new, listed or not.
    pub new: usize,
    /// The message reminds about open items: nothing is new.
    pub reminder: bool,
    /// A test the user asked for: marked as such, and nothing counts as delivered.
    pub test: bool,
}

impl Selection<'_> {
    /// Items to mark delivered once the message is accepted: the listed ones only.
    pub fn delivered(&self) -> Vec<DeliveredItem> {
        self.listed
            .iter()
            .map(|(item, _)| DeliveredItem {
                subject: item.subject.clone(),
                episode: item.episode,
                revision: item.revision,
            })
            .collect()
    }
}

/// Whether a subscription with these kinds and scope includes an item for a user now: eligible,
/// unresolved, visible to the user, of an included kind and in scope. Snoozes are not considered.
fn includes(
    user: &UiUser,
    kinds: &[AttentionKind],
    covers: impl Fn(Option<&str>) -> bool,
    item: &AttentionItem,
    now: Timestamp,
) -> bool {
    item.eligible(now)
        && visible(user, item)
        && kinds.contains(&item.kind)
        && covers(item.project.as_deref())
}

/// Selects the items of one subscription: eligible, unresolved, visible to the user, in scope and
/// kinds, and not snoozed by the user. Episodes never delivered come first, then items revised since
/// they were delivered, then unchanged ones, each oldest first: items left out by the cap (never
/// marked delivered) lead the next digest, and an often revised item cannot crowd out a new one.
/// A subscription that lists only new items leaves the unchanged ones out and counts them as more.
pub fn select<'a>(
    items: &'a [AttentionItem],
    snoozes: &[AttentionSnooze],
    delivered: &[DeliveredItem],
    user: &UiUser,
    subscription: &AttentionSubscription,
    cap: usize,
    now: Timestamp,
) -> Selection<'a> {
    let delivered: HashMap<(&str, i64), i64> = delivered
        .iter()
        .map(|item| ((item.subject.as_str(), item.episode), item.revision))
        .collect();
    // Rank 0: never delivered to this subscription; 1: delivered at an older revision; 2: unchanged.
    let mut included: Vec<(&AttentionItem, u8)> = items
        .iter()
        .filter(|item| {
            includes(
                user,
                &subscription.kinds,
                |project| subscription.covers(project),
                item,
                now,
            )
        })
        .filter(|item| !snoozes.iter().any(|snooze| snooze.hides(item, now)))
        .map(|item| {
            let rank = match delivered.get(&(item.subject.as_str(), item.episode)) {
                None => 0,
                Some(revision) if *revision < item.revision => 1,
                Some(_) => 2,
            };
            (item, rank)
        })
        .collect();
    included.sort_by(|(a, a_rank), (b, b_rank)| {
        a_rank
            .cmp(b_rank)
            .then(a.opened_at.cmp(&b.opened_at))
            .then(a.subject.cmp(&b.subject))
    });
    let mut included: Vec<(&AttentionItem, bool)> = included
        .into_iter()
        .map(|(item, rank)| (item, rank < 2))
        .collect();
    let mut selection = Selection {
        only_new: subscription.only_new,
        ..Selection::default()
    };
    let open = included.len();
    if selection.only_new {
        included.retain(|(_, new)| *new);
    }
    for (item, new) in &included {
        match item.kind {
            AttentionKind::Decision => selection.decisions += 1,
            AttentionKind::People => selection.people += 1,
            AttentionKind::Stuck => selection.stuck += 1,
            _ => selection.system += 1,
        }
        selection.new += usize::from(*new);
    }
    included.truncate(cap);
    selection.more = open - included.len();
    selection.listed = included;
    selection
}

/// What a subscription that lists only new items counts as already sent when it is saved, so that
/// what is open then is not sent as new: every open item it includes, snoozed or not, that it did
/// not include before. `previous` is the subscription as stored before, if it listed only new
/// items already: what it included stays as it was, so a pending new item is still sent. Saving
/// without the option, or a subscription that lists everything, needs no baseline.
///
/// Items already delivered at an older revision keep that record (see the store), so they still
/// count as changed. Items in their grace period are left out: they become new when they appear.
pub fn baseline(
    items: &[AttentionItem],
    user: &UiUser,
    settings: &SubscriptionSettings,
    previous: Option<&AttentionSubscription>,
    now: Timestamp,
) -> Vec<DeliveredItem> {
    if !settings.only_new {
        return Vec::new();
    }
    let previous = previous.filter(|previous| previous.only_new);
    items
        .iter()
        .filter(|item| {
            includes(
                user,
                &settings.kinds,
                |project| settings.covers(project),
                item,
                now,
            )
        })
        .filter(|item| {
            !previous.is_some_and(|previous| {
                includes(
                    user,
                    &previous.kinds,
                    |project| previous.covers(project),
                    item,
                    now,
                )
            })
        })
        .map(|item| DeliveredItem {
            subject: item.subject.clone(),
            episode: item.episode,
            revision: item.revision,
        })
        .collect()
}

/// [`baseline`] from the database: the account's grants and the open items now.
pub fn baseline_now(
    db: &Db,
    user_id: &str,
    settings: &SubscriptionSettings,
    previous: Option<&AttentionSubscription>,
    now: Timestamp,
) -> Result<Vec<DeliveredItem>> {
    if !settings.only_new {
        return Ok(Vec::new());
    }
    let Some(user) = db.get_ui_user(user_id)? else {
        return Ok(Vec::new());
    };
    let items = db.list_attention_items()?;
    Ok(baseline(&items, &user, settings, previous, now))
}

/// The email address of an account, from configuration.
pub fn email_address<'a>(config: &'a Config, user_id: &str) -> Option<&'a str> {
    config
        .ui_access
        .as_ref()?
        .accounts
        .get(user_id)?
        .email
        .as_deref()
}

/// The ntfy topic of an account, from configuration.
pub fn ntfy_topic<'a>(config: &'a Config, user_id: &str) -> Option<&'a str> {
    config
        .ui_access
        .as_ref()?
        .accounts
        .get(user_id)?
        .ntfy_topic
        .as_deref()
}

/// Where a subscription's digests go now: the account's address or topic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recipient<'a> {
    Email(&'a str),
    Ntfy(&'a str),
}

impl Recipient<'_> {
    /// Recorded on the batch: the address, or `ntfy:<topic>`.
    pub fn label(&self) -> String {
        match self {
            Self::Email(address) => (*address).to_owned(),
            Self::Ntfy(topic) => format!("ntfy:{topic}"),
        }
    }
}

/// Why a subscription's digests cannot be sent to its destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unavailable {
    EmailOff,
    NoAddress,
    NtfyOff,
    NoTopic,
    /// Saved by a newer controller with a destination this one does not know.
    UnknownDestination,
}

impl Unavailable {
    /// Completes "Digests are not sent: …".
    pub fn reason(self) -> &'static str {
        match self {
            Self::EmailOff => "email is not set up on this instance",
            Self::NoAddress => "your account has no email address",
            Self::NtfyOff => "ntfy is not set up on this instance",
            Self::NoTopic => "your account has no ntfy topic",
            Self::UnknownDestination => "the destination was saved by a newer version of ArtiDezi",
        }
    }

    /// Why a batch was cancelled, as recorded on it.
    fn note(self) -> &'static str {
        match self {
            Self::EmailOff => "Email is not configured on this instance.",
            Self::NoAddress => "The account has no email address.",
            Self::NtfyOff => "ntfy is not configured on this instance.",
            Self::NoTopic => "The account has no ntfy topic.",
            Self::UnknownDestination => "The subscription's destination is unknown.",
        }
    }
}

/// The recipient of a destination for an account, or why it has none. The instance must have the
/// destination's transport configured, and the account its address or topic.
pub fn recipient<'a>(
    config: &'a Config,
    user_id: &str,
    destination: DigestDestination,
) -> std::result::Result<Recipient<'a>, Unavailable> {
    let notifications = config.instance.notifications.as_ref();
    match destination {
        DigestDestination::Email => {
            if !notifications.is_some_and(|n| n.email.is_some()) {
                return Err(Unavailable::EmailOff);
            }
            email_address(config, user_id)
                .map(Recipient::Email)
                .ok_or(Unavailable::NoAddress)
        }
        DigestDestination::Ntfy => {
            if !notifications.is_some_and(|n| n.ntfy.is_some()) {
                return Err(Unavailable::NtfyOff);
            }
            ntfy_topic(config, user_id)
                .map(Recipient::Ntfy)
                .ok_or(Unavailable::NoTopic)
        }
        DigestDestination::Unknown => Err(Unavailable::UnknownDestination),
    }
}

/// Why each destination cannot be used by an account now; `None` where it can.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DestinationStatus {
    pub email: Option<Unavailable>,
    pub ntfy: Option<Unavailable>,
}

impl DestinationStatus {
    pub fn of(config: &Config, user_id: &str) -> Self {
        Self {
            email: recipient(config, user_id, DigestDestination::Email).err(),
            ntfy: recipient(config, user_id, DigestDestination::Ntfy).err(),
        }
    }

    /// Why a subscription with this destination is not sent, if it is not.
    pub fn unavailable(&self, destination: DigestDestination) -> Option<Unavailable> {
        match destination {
            DigestDestination::Email => self.email,
            DigestDestination::Ntfy => self.ntfy,
            DigestDestination::Unknown => Some(Unavailable::UnknownDestination),
        }
    }

    /// Destinations the account can choose, in the order offered.
    pub fn available(&self) -> Vec<DigestDestination> {
        [DigestDestination::Email, DigestDestination::Ntfy]
            .into_iter()
            .filter(|destination| self.unavailable(*destination).is_none())
            .collect()
    }
}

/// Moves due subscriptions to their next run and queues a batch for each run that came due.
/// After downtime, a subscription gets at most one late batch. Immediate subscriptions queue a
/// batch when something new appeared, after the coalescing wait and within the rate limit, or when
/// a reminder is due. Returns the queued batches.
pub fn schedule(db: &Db, config: &Config, now: Timestamp) -> Result<usize> {
    let users: BTreeMap<String, UiUser> = db
        .list_ui_users()?
        .into_iter()
        .map(|user| (user.id.clone(), user))
        .collect();
    let pending = db.pending_attention_digest_subscriptions()?;
    // Read once per pass, and only if an immediate subscription needs them.
    let mut items: Option<Vec<AttentionItem>> = None;
    let mut queued = 0;
    for subscription in db.list_attention_subscriptions(None)? {
        if !subscription.enabled {
            continue;
        }
        let Some(user) = users.get(&subscription.user_id) else {
            continue;
        };
        let recipient = recipient(config, &user.id, subscription.destination)
            .ok()
            .filter(|_| !user.disabled)
            .map(|recipient| recipient.label());
        let address = recipient.as_deref();
        match subscription.cadence {
            DigestCadence::Daily | DigestCadence::Weekly => {
                queued += usize::from(scheduled(db, &subscription, user, address, now)?);
            }
            DigestCadence::Immediate => {
                if pending.contains(&subscription.id) {
                    continue;
                }
                let items = match &mut items {
                    Some(items) => items,
                    None => items.insert(db.list_attention_items()?),
                };
                queued += usize::from(immediate(db, &subscription, user, address, items, now)?);
            }
            DigestCadence::Unknown => {}
        }
    }
    Ok(queued)
}

/// Schedules a daily or weekly subscription; returns whether a batch was queued.
fn scheduled(
    db: &Db,
    subscription: &AttentionSubscription,
    user: &UiUser,
    address: Option<&str>,
    now: Timestamp,
) -> Result<bool> {
    let timezone = user.timezone.as_str();
    let next = next_scheduled_run(subscription.into(), timezone, now);
    let due = subscription
        .next_run_at
        .filter(|_| subscription.next_run_timezone.as_deref() == Some(timezone));
    match (due, address) {
        // The user changed time zone, or the run was never computed: schedule afresh.
        (None, _) => {
            db.reschedule_attention_subscription(
                &subscription.id,
                subscription.version,
                (next, Some(timezone)),
            )?;
        }
        (Some(due), Some(address)) if due <= now => {
            return Ok(db
                .enqueue_attention_digest(subscription, due, (next, Some(timezone)), address, now)?
                .is_some());
        }
        (Some(due), None) if due <= now => {
            db.reschedule_attention_subscription(
                &subscription.id,
                subscription.version,
                (next, Some(timezone)),
            )?;
        }
        (Some(_), _) => {}
    }
    Ok(false)
}

/// Schedules an immediate subscription without a pending batch; returns whether one was queued.
///
/// Something new opens a coalescing wait, stored as the next run so that it survives a restart,
/// and never ending before the rate limit allows the next message. When the wait is over, a batch
/// is queued and lists everything new by then. Without anything new, a due reminder is queued
/// at once, within the same rate limit.
fn immediate(
    db: &Db,
    subscription: &AttentionSubscription,
    user: &UiUser,
    address: Option<&str>,
    items: &[AttentionItem],
    now: Timestamp,
) -> Result<bool> {
    let timezone = Some(user.timezone.as_str());
    let Some(address) = address else {
        if subscription.next_run_at.is_some() {
            db.reschedule_attention_subscription(
                &subscription.id,
                subscription.version,
                (None, timezone),
            )?;
        }
        return Ok(false);
    };
    let snoozes = db.list_attention_snoozes(&user.id)?;
    let delivered = db.attention_deliveries(&subscription.id)?;
    let selection = select(
        items,
        &snoozes,
        &delivered,
        user,
        subscription,
        usize::MAX,
        now,
    );
    // Failed attempts count too, so a broken mail server is not tried more often.
    let allowed = [subscription.last_sent_at, subscription.last_error_at]
        .into_iter()
        .flatten()
        .max()
        .map_or(now, |last| {
            last + SignedDuration::from_secs(IMMEDIATE_INTERVAL_SECONDS)
        });
    let enqueue = |due: Timestamp| -> Result<bool> {
        Ok(db
            .enqueue_attention_digest(subscription, due, (None, timezone), address, now)?
            .is_some())
    };
    if selection.new > 0 {
        match subscription.next_run_at {
            None => {
                let wait = now + SignedDuration::from_secs(IMMEDIATE_COALESCE_SECONDS);
                db.reschedule_attention_subscription(
                    &subscription.id,
                    subscription.version,
                    (Some(wait.max(allowed)), timezone),
                )?;
                Ok(false)
            }
            Some(due) if due <= now => enqueue(due),
            Some(_) => Ok(false),
        }
    } else if !selection.listed.is_empty() && reminder_due(subscription, now) && allowed <= now {
        enqueue(now)
    } else {
        // What was new went away during the wait.
        if subscription.next_run_at.is_some() {
            db.reschedule_attention_subscription(
                &subscription.id,
                subscription.version,
                (None, timezone),
            )?;
        }
        Ok(false)
    }
}

/// What happened to the batches attempted in one pass.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DeliveryReport {
    pub sent: usize,
    pub cancelled: usize,
    pub retrying: usize,
    pub failed: usize,
}

/// The wait before the next attempt after `attempts` failed ones, or none when they ran out.
/// An immediate subscription's rate limit covers retries too, so it never waits less than that.
pub fn retry_delay(attempts: u32, cadence: DigestCadence) -> Option<SignedDuration> {
    let floor = match cadence {
        DigestCadence::Immediate => IMMEDIATE_INTERVAL_SECONDS,
        _ => 0,
    };
    (attempts < MAX_ATTEMPTS)
        .then(|| RETRY_DELAYS_SECONDS.get(attempts as usize - 1).copied())
        .flatten()
        .map(|delay| SignedDuration::from_secs(delay.max(floor)))
}

/// What one attempt of a batch would send now, or why it is cancelled.
pub enum Prepared {
    Send {
        message: DigestMessage,
        delivered: Vec<DeliveredItem>,
        /// The subscription's cadence as built, which decides how soon a failure is retried.
        cadence: DigestCadence,
    },
    Cancel(&'static str),
    /// The batch is no longer pending, or kept changing while it was built: nothing to do now.
    Skip,
}

/// Builds attempts again when what they were built from changed before they were released.
const PREPARE_ROUNDS: usize = 3;

/// Rebuilds a pending batch from current state: subscription, account, grants, address, items,
/// snoozes and deliveries are all read again, in one transaction. The message is released only if
/// the batch is still pending and the subscription and account still match what it was built from;
/// otherwise it is built again, so a deletion, pause or change during preparation is never missed.
pub fn prepare(db: &Db, config: &Config, batch_id: &str, now: Timestamp) -> Result<Prepared> {
    prepare_with(db, config, batch_id, now, &mut || {})
}

/// [`prepare`], running `before_claim` between reading and releasing each build.
fn prepare_with(
    db: &Db,
    config: &Config,
    batch_id: &str,
    now: Timestamp,
    before_claim: &mut dyn FnMut(),
) -> Result<Prepared> {
    for _ in 0..PREPARE_ROUNDS {
        let Some(snapshot) = db.attention_digest_snapshot(batch_id)? else {
            return Ok(Prepared::Skip);
        };
        // An immediate subscription keeps its rate limit on every attempt, including a retry
        // queued while it had another cadence.
        if let Some(subscription) = &snapshot.subscription
            && subscription.cadence == DigestCadence::Immediate
            && let Some(last) = [subscription.last_sent_at, subscription.last_error_at]
                .into_iter()
                .flatten()
                .max()
        {
            let allowed = last + SignedDuration::from_secs(IMMEDIATE_INTERVAL_SECONDS);
            if allowed > now {
                db.defer_attention_digest(batch_id, allowed)?;
                return Ok(Prepared::Skip);
            }
        }
        let built = match build(config, &snapshot, now) {
            Ok(built) => built,
            Err(reason) => return Ok(Prepared::Cancel(reason)),
        };
        before_claim();
        if db.claim_attention_digest(batch_id, &built.claim())? {
            return Ok(Prepared::Send {
                message: built.message,
                delivered: built.delivered,
                cadence: built.cadence,
            });
        }
    }
    Ok(Prepared::Skip)
}

/// One build of a batch, before it is released.
struct Built {
    message: DigestMessage,
    /// The address or topic, as recorded on the batch.
    destination: String,
    delivered: Vec<DeliveredItem>,
    cadence: DigestCadence,
    subscription_version: i64,
    user_revision: i64,
    items: u32,
    new_items: u32,
    reminder: bool,
}

impl Built {
    fn claim(&self) -> DigestClaim<'_> {
        DigestClaim {
            subscription_version: self.subscription_version,
            user_revision: self.user_revision,
            destination: &self.destination,
            items: self.items,
            new_items: self.new_items,
            reminder: self.reminder,
        }
    }
}

/// Builds a batch's message from one snapshot, or says why it is cancelled.
fn build(
    config: &Config,
    snapshot: &DigestSnapshot,
    now: Timestamp,
) -> std::result::Result<Built, &'static str> {
    let subscription = snapshot
        .subscription
        .as_ref()
        .ok_or("The subscription was deleted.")?;
    if !subscription.enabled {
        return Err("The subscription is paused.");
    }
    let user = snapshot
        .user
        .as_ref()
        .filter(|user| !user.disabled && user.id == subscription.user_id)
        .ok_or("The account is disabled.")?;
    let recipient =
        recipient(config, &user.id, subscription.destination).map_err(Unavailable::note)?;
    let cap = cap(config, recipient);
    let mut selection = select(
        &snapshot.items,
        &snapshot.snoozes,
        &snapshot.delivered,
        user,
        subscription,
        cap,
        now,
    );
    // Without anything new, a due reminder lists what is open; without that, nothing is sent.
    // It is due by the time of this attempt, so a run caught up after downtime still reminds.
    selection.reminder =
        selection.new == 0 && !selection.listed.is_empty() && reminder_due(subscription, now);
    if selection.new == 0 && !selection.reminder {
        return Err("Nothing new.");
    }
    let message = match recipient {
        Recipient::Email(address) => DigestMessage::Email(Box::new(render(
            config,
            user,
            subscription,
            address,
            &selection,
            now,
        ))),
        Recipient::Ntfy(topic) => {
            let (message, shown) = push::render(config, subscription, topic, &selection, now);
            // What did not fit is summarized as more and not delivered.
            selection.more += selection.listed.len() - shown;
            selection.listed.truncate(shown);
            DigestMessage::Ntfy(Box::new(message))
        }
    };
    Ok(Built {
        message,
        destination: recipient.label(),
        delivered: selection.delivered(),
        cadence: subscription.cadence,
        subscription_version: subscription.version,
        user_revision: user.revision,
        items: selection.listed.len() as u32,
        new_items: selection.new as u32,
        reminder: selection.reminder,
    })
}

/// Why a test message cannot be sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestRefused {
    /// The subscription does not exist or belongs to someone else.
    NotFound,
    AccountDisabled,
    Unavailable(Unavailable),
}

/// A test message for one of a user's subscriptions, and where it goes.
#[derive(Debug)]
pub struct TestDigest {
    pub message: DigestMessage,
    /// The address, or `ntfy:<topic>`.
    pub destination: String,
    /// What it was built from.
    pub subscription_version: i64,
    pub user_revision: i64,
}

/// Builds a test of a subscription's digest: what its next digest would list now, from the same
/// selection and renderers, marked as a test. When nothing is new, it lists what is open (as a
/// reminder when one is due), or says that nothing is, so delivery can be checked at any time. It
/// reads one consistent snapshot and changes nothing: no batch, no delivery record, no schedule,
/// rate limit or error. Paused subscriptions can be tested too. Send it only while
/// [`test_still_current`] holds, as a batch is claimed before it is sent.
pub fn test_digest(
    db: &Db,
    config: &Config,
    user_id: &str,
    subscription_id: &str,
    now: Timestamp,
) -> Result<std::result::Result<TestDigest, TestRefused>> {
    let Some(snapshot) = db
        .attention_subscription_snapshot(subscription_id)?
        .filter(|snapshot| snapshot.subscription.user_id == user_id)
    else {
        return Ok(Err(TestRefused::NotFound));
    };
    let subscription = &snapshot.subscription;
    let Some(user) = snapshot.user.as_ref().filter(|user| !user.disabled) else {
        return Ok(Err(TestRefused::AccountDisabled));
    };
    let recipient = match recipient(config, user_id, subscription.destination) {
        Ok(recipient) => recipient,
        Err(reason) => return Ok(Err(TestRefused::Unavailable(reason))),
    };
    let cap = cap(config, recipient);
    let (items, snoozes, delivered) = (&snapshot.items, &snapshot.snoozes, &snapshot.delivered);
    let mut selection = select(items, snoozes, delivered, user, subscription, cap, now);
    // Nothing new: a real digest would remind or not be sent, so the test lists what is open.
    if selection.new == 0 {
        let everything = AttentionSubscription {
            only_new: false,
            ..subscription.clone()
        };
        selection = select(items, snoozes, delivered, user, &everything, cap, now);
        selection.reminder = !selection.listed.is_empty() && reminder_due(subscription, now);
    }
    selection.test = true;
    let message = match recipient {
        Recipient::Email(address) => DigestMessage::Email(Box::new(render(
            config,
            user,
            subscription,
            address,
            &selection,
            now,
        ))),
        Recipient::Ntfy(topic) => DigestMessage::Ntfy(Box::new(
            push::render(config, subscription, topic, &selection, now).0,
        )),
    };
    Ok(Ok(TestDigest {
        message,
        destination: recipient.label(),
        subscription_version: subscription.version,
        user_revision: user.revision,
    }))
}

/// Whether what a test was built from is unchanged: the subscription still has its version and
/// owner, and the account is enabled at the same revision, so grants are the same.
pub fn test_still_current(
    db: &Db,
    user_id: &str,
    subscription_id: &str,
    test: &TestDigest,
) -> Result<bool> {
    Ok(db.attention_subscription_current(
        subscription_id,
        test.subscription_version,
        user_id,
        test.user_revision,
    )?)
}

/// Sends a test unless what it was built from changed: the final check runs in the same call,
/// immediately before the transport, as a batch's claim does in [`deliver`]. `None` means it is
/// stale and must be built again; nothing was sent.
pub fn send_test(
    db: &Db,
    user_id: &str,
    subscription_id: &str,
    test: &TestDigest,
    transport: &dyn Transport,
) -> Result<Option<std::result::Result<(), SendError>>> {
    send_test_with(db, user_id, subscription_id, test, transport, &mut || {})
}

/// [`send_test`], running `before_check` before the final check, as a wait would.
fn send_test_with(
    db: &Db,
    user_id: &str,
    subscription_id: &str,
    test: &TestDigest,
    transport: &dyn Transport,
    before_check: &mut dyn FnMut(),
) -> Result<Option<std::result::Result<(), SendError>>> {
    before_check();
    if !test_still_current(db, user_id, subscription_id, test)? {
        return Ok(None);
    }
    Ok(Some(transport.send(&test.message)))
}

/// How many items one message to this recipient lists at most.
fn cap(config: &Config, recipient: Recipient<'_>) -> usize {
    let notifications = config.instance.notifications.as_ref();
    match recipient {
        Recipient::Email(_) => notifications
            .and_then(|n| n.email.as_ref())
            .map(|email| email.max_items_per_message),
        Recipient::Ntfy(_) => notifications
            .and_then(|n| n.ntfy.as_ref())
            .map(|ntfy| ntfy.max_items_per_message),
    }
    .unwrap_or(1) as usize
}

/// Attempts every due batch. The mail or ntfy server is contacted between short database
/// operations, never while the database lock is held. An item counts as delivered only after the
/// server accepted the message; a crash between acceptance and recording it can send a duplicate.
pub fn deliver(
    db: &Db,
    config: &Config,
    transport: &dyn Transport,
    now: Timestamp,
) -> Result<DeliveryReport> {
    deliver_with(db, config, transport, now, &mut || {})
}

fn deliver_with(
    db: &Db,
    config: &Config,
    transport: &dyn Transport,
    now: Timestamp,
    before_claim: &mut dyn FnMut(),
) -> Result<DeliveryReport> {
    let mut report = DeliveryReport::default();
    for batch in db.due_attention_digests(now)? {
        let (message, delivered, cadence) =
            match prepare_with(db, config, &batch.id, now, before_claim)? {
                Prepared::Cancel(reason) => {
                    if db.cancel_attention_digest(&batch.id, reason, now)? {
                        report.cancelled += 1;
                    }
                    continue;
                }
                Prepared::Skip => continue,
                Prepared::Send {
                    message,
                    delivered,
                    cadence,
                } => (message, delivered, cadence),
            };
        match transport.send(&message) {
            Ok(()) => {
                db.attention_digest_sent(&batch.id, &delivered, now)?;
                report.sent += 1;
            }
            Err(error) => {
                let attempts = batch.attempts + 1;
                let retry = (!error.permanent)
                    .then(|| retry_delay(attempts, cadence))
                    .flatten()
                    .map(|delay| now + delay);
                let message: String = error.message.chars().take(300).collect();
                tracing::warn!(batch = %batch.id, attempts, permanent = error.permanent, "digest delivery failed: {message}");
                db.attention_digest_failed(&batch.id, &message, retry, now)?;
                if retry.is_some() {
                    report.retrying += 1;
                } else {
                    report.failed += 1;
                }
            }
        }
    }
    db.prune_attention_digests(now)?;
    Ok(report)
}

#[cfg(test)]
mod tests;
