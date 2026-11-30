// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Attention digests: scheduled messages listing what needs a person.
//!
//! A subscription's digest is sent only when at least one included item is new to it: never
//! delivered to this subscription, or delivered at an older revision. It then lists everything
//! still open in its scope. Content is rebuilt from current state before every attempt, so grants,
//! accounts, subscriptions, addresses, snoozes and resolutions are always checked again. Delivery
//! reads only the database and the configuration, never the forge, and does not depend on the
//! automatic-work pause. Callers run it outside the serialized controller operation; the mail
//! server is contacted without holding the database lock.

mod render;
pub mod smtp;

use std::collections::{BTreeMap, HashMap};

use artidezi_config::Config;
use artidezi_contract::time::{SignedDuration, Timestamp};
use artidezi_store::Db;
use artidezi_store::db::{DigestClaim, DigestSnapshot, UiUser};
use artidezi_store::model::*;
use jiff::tz::TimeZone;

pub use render::{DigestEmail, render};

use crate::Result;

/// Subscriptions one user may have.
pub const MAX_SUBSCRIPTIONS_PER_USER: usize = 20;
/// Attempts of one batch before it fails for good.
pub const MAX_ATTEMPTS: u32 = 5;
/// Waits before the second, third, fourth and fifth attempt.
const RETRY_DELAYS_SECONDS: [i64; 4] = [60, 300, 1_800, 3_600];

/// A failed hand-over to the mail server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendError {
    pub message: String,
    /// The server refused for good (a 5xx reply): retrying would not help.
    pub permanent: bool,
}

/// Hands a message to a mail server. `Ok` means the server accepted it.
pub trait Mailer: Send + Sync {
    fn send(&self, email: &DigestEmail) -> std::result::Result<(), SendError>;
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

/// The first daily run strictly after `after`, at `time` in `timezone`.
///
/// Daylight-saving changes: a time skipped by a forward change runs that day as many minutes after
/// the gap as it would have been into it (02:30 becomes 03:30); a time that occurs twice runs at
/// its first occurrence.
pub fn next_daily_run(time: &str, timezone: &str, after: Timestamp) -> Option<Timestamp> {
    let time = parse_time(time)?;
    let zone = time_zone(timezone)?;
    let mut date = after.as_jiff().to_zoned_datetime(zone.clone()).date();
    for _ in 0..3 {
        // `to_zoned_datetime` resolves gaps and folds compatibly, as documented above.
        let at = date
            .to_datetime(time)
            .to_zoned_datetime(zone.clone())
            .ok()?
            .timestamp();
        if at > after.as_jiff() {
            return Some(at.into());
        }
        date = date.tomorrow().ok()?;
    }
    None
}

/// The next run of a subscription for a user's time zone; none while it is paused.
pub fn next_run(
    subscription_time: &str,
    enabled: bool,
    timezone: &str,
    now: Timestamp,
) -> Option<Timestamp> {
    enabled
        .then(|| next_daily_run(subscription_time, timezone, now))
        .flatten()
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
    /// Included items beyond the cap.
    pub more: usize,
    /// Included items per kind, listed or not.
    pub decisions: usize,
    pub stuck: usize,
    pub system: usize,
    /// Included items that are new, listed or not.
    pub new: usize,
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

/// Selects the items of one subscription: eligible, unresolved, visible to the user, in scope and
/// kinds, and not snoozed by the user. Episodes never delivered come first, then items revised since
/// they were delivered, then unchanged ones, each oldest first: items left out by the cap (never
/// marked delivered) lead the next digest, and an often revised item cannot crowd out a new one.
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
        .filter(|item| item.eligible(now) && visible(user, item))
        .filter(|item| subscription.kinds.contains(&item.kind))
        .filter(|item| subscription.covers(item.project.as_deref()))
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
    let mut selection = Selection::default();
    for (item, new) in &included {
        match item.kind {
            AttentionKind::Decision => selection.decisions += 1,
            AttentionKind::Stuck => selection.stuck += 1,
            _ => selection.system += 1,
        }
        selection.new += usize::from(*new);
    }
    selection.more = included.len().saturating_sub(cap);
    included.truncate(cap);
    selection.listed = included;
    selection
}

/// The address of an account, from configuration.
pub fn destination<'a>(config: &'a Config, user_id: &str) -> Option<&'a str> {
    config
        .ui_access
        .as_ref()?
        .accounts
        .get(user_id)?
        .email
        .as_deref()
}

/// Moves due subscriptions to their next run and queues a batch for each run that came due.
/// After downtime, a subscription gets at most one late batch. Returns the queued batches.
pub fn schedule(db: &Db, config: &Config, now: Timestamp) -> Result<usize> {
    let users: BTreeMap<String, UiUser> = db
        .list_ui_users()?
        .into_iter()
        .map(|user| (user.id.clone(), user))
        .collect();
    let emails = config
        .instance
        .notifications
        .as_ref()
        .is_some_and(|n| n.email.is_some());
    let mut queued = 0;
    for subscription in db.list_attention_subscriptions(None)? {
        if !subscription.enabled || subscription.cadence != DigestCadence::Daily {
            continue;
        }
        let Some(user) = users.get(&subscription.user_id) else {
            continue;
        };
        let timezone = user.timezone.as_str();
        let next = next_daily_run(&subscription.time, timezone, now);
        let due = subscription
            .next_run_at
            .filter(|_| subscription.next_run_timezone.as_deref() == Some(timezone));
        match due {
            // The user changed time zone, or the run was never computed: schedule afresh.
            None => {
                db.reschedule_attention_subscription(
                    &subscription.id,
                    subscription.version,
                    (next, Some(timezone)),
                )?;
            }
            Some(due) if due <= now => {
                let address = destination(config, &user.id).filter(|_| emails && !user.disabled);
                match address {
                    Some(address) => {
                        queued += usize::from(
                            db.enqueue_attention_digest(
                                &subscription,
                                due,
                                (next, Some(timezone)),
                                address,
                                now,
                            )?
                            .is_some(),
                        );
                    }
                    None => {
                        db.reschedule_attention_subscription(
                            &subscription.id,
                            subscription.version,
                            (next, Some(timezone)),
                        )?;
                    }
                }
            }
            Some(_) => {}
        }
    }
    Ok(queued)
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
pub fn retry_delay(attempts: u32) -> Option<SignedDuration> {
    (attempts < MAX_ATTEMPTS)
        .then(|| RETRY_DELAYS_SECONDS.get(attempts as usize - 1).copied())
        .flatten()
        .map(SignedDuration::from_secs)
}

/// What one attempt of a batch would send now, or why it is cancelled.
pub enum Prepared {
    Send {
        email: Box<DigestEmail>,
        delivered: Vec<DeliveredItem>,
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
        let built = match build(config, &snapshot, now) {
            Ok(built) => built,
            Err(reason) => return Ok(Prepared::Cancel(reason)),
        };
        before_claim();
        if db.claim_attention_digest(batch_id, &built.claim())? {
            return Ok(Prepared::Send {
                email: built.email,
                delivered: built.delivered,
            });
        }
    }
    Ok(Prepared::Skip)
}

/// One build of a batch, before it is released.
struct Built {
    email: Box<DigestEmail>,
    delivered: Vec<DeliveredItem>,
    subscription_version: i64,
    user_revision: i64,
    items: u32,
    new_items: u32,
}

impl Built {
    fn claim(&self) -> DigestClaim<'_> {
        DigestClaim {
            subscription_version: self.subscription_version,
            user_revision: self.user_revision,
            destination: &self.email.to,
            items: self.items,
            new_items: self.new_items,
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
    let settings = config
        .instance
        .notifications
        .as_ref()
        .and_then(|n| n.email.as_ref())
        .ok_or("Email is not configured on this instance.")?;
    let address = destination(config, &user.id).ok_or("The account has no email address.")?;
    let cap = settings.max_items_per_message as usize;
    let selection = select(
        &snapshot.items,
        &snapshot.snoozes,
        &snapshot.delivered,
        user,
        subscription,
        cap,
        now,
    );
    if selection.new == 0 {
        return Err("Nothing new.");
    }
    Ok(Built {
        email: Box::new(render(config, user, subscription, address, &selection, now)),
        delivered: selection.delivered(),
        subscription_version: subscription.version,
        user_revision: user.revision,
        items: selection.listed.len() as u32,
        new_items: selection.new as u32,
    })
}

/// Attempts every due batch. The mail server is contacted between short database operations,
/// never while the database lock is held. An item counts as delivered only after the server
/// accepted the message; a crash between acceptance and recording it can send a duplicate.
pub fn deliver(
    db: &Db,
    config: &Config,
    mailer: &dyn Mailer,
    now: Timestamp,
) -> Result<DeliveryReport> {
    deliver_with(db, config, mailer, now, &mut || {})
}

fn deliver_with(
    db: &Db,
    config: &Config,
    mailer: &dyn Mailer,
    now: Timestamp,
    before_claim: &mut dyn FnMut(),
) -> Result<DeliveryReport> {
    let mut report = DeliveryReport::default();
    for batch in db.due_attention_digests(now)? {
        let (email, delivered) = match prepare_with(db, config, &batch.id, now, before_claim)? {
            Prepared::Cancel(reason) => {
                if db.cancel_attention_digest(&batch.id, reason, now)? {
                    report.cancelled += 1;
                }
                continue;
            }
            Prepared::Skip => continue,
            Prepared::Send { email, delivered } => (email, delivered),
        };
        match mailer.send(&email) {
            Ok(()) => {
                db.attention_digest_sent(&batch.id, &delivered, now)?;
                report.sent += 1;
            }
            Err(error) => {
                let attempts = batch.attempts + 1;
                let retry = (!error.permanent)
                    .then(|| retry_delay(attempts))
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
