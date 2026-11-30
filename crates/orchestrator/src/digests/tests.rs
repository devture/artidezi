// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

use std::io::{BufRead, BufReader, Write as _};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use artidezi_config::model::{
    EmailNotifications, Notifications, Smtp, SmtpTls, UiAccessConfig, UiAccountConfig,
    UiProjectGrant,
};
use artidezi_store::db::UiGrant;

use super::*;

fn at(seconds: i64) -> Timestamp {
    Timestamp::parse_rfc3339("2026-01-05T00:00:00Z").unwrap() + SignedDuration::from_secs(seconds)
}

const DAY: i64 = 86_400;

fn config(cap: u32) -> Config {
    let mut config =
        artidezi_config::parse(include_str!("../../../config/tests/fixtures/valid.yaml")).unwrap();
    config.instance.web_base_url = Some("https://artidezi.example.com/".into());
    config.instance.notifications = Some(Notifications {
        email: Some(EmailNotifications {
            smtp: Smtp {
                host: "localhost".into(),
                port: 25,
                tls: SmtpTls::None,
                username: None,
                password_ref: None,
                timeout_seconds: 5,
            },
            from_address: "artidezi@example.com".into(),
            from_name: None,
            max_items_per_message: cap,
        }),
    });
    let account = |email: &str| UiAccountConfig {
        display_name: "User".into(),
        initial_password_hash: String::new(),
        disabled: false,
        instance_admin: false,
        grants: BTreeMap::from([("app".into(), UiProjectGrant::Read)]),
        email: Some(email.into()),
    };
    config.ui_access = Some(UiAccessConfig {
        schema_version: 1,
        accounts: BTreeMap::from([
            ("ann".into(), account("ann@example.com")),
            ("root".into(), account("root@example.com")),
        ]),
    });
    config
}

fn user(id: &str, admin: bool, grants: &[&str]) -> UiUser {
    UiUser {
        id: id.into(),
        display_name: id.into(),
        password_hash: String::new(),
        disabled: false,
        instance_admin: admin,
        grants: grants
            .iter()
            .map(|project| ((*project).to_owned(), UiGrant::Read))
            .collect(),
        revision: 1,
        password_change_required: false,
        managed_by_config: true,
        timezone: "UTC".into(),
        timezone_initialized: true,
    }
}

fn observed(
    subject: &str,
    project: Option<&str>,
    kind: AttentionKind,
    reason: &str,
    since: i64,
) -> AttentionObservation {
    AttentionObservation {
        subject: subject.into(),
        project: project.map(str::to_owned),
        kind,
        severity: AttentionSeverity::Action,
        reason: reason.into(),
        since: at(since),
        grace_seconds: 0,
        details: AttentionDetails {
            label: format!("{subject} label"),
            untrusted_title: format!("Title of {subject}"),
            ..Default::default()
        },
    }
}

fn decision(subject: &str, since: i64) -> AttentionObservation {
    observed(
        subject,
        Some("app"),
        AttentionKind::Decision,
        "review_needed",
        since,
    )
}

fn stuck(subject: &str) -> AttentionObservation {
    observed(
        subject,
        Some("app"),
        AttentionKind::Stuck,
        "waiting_for_ci",
        0,
    )
}

fn settings(kinds: &[AttentionKind]) -> SubscriptionSettings {
    SubscriptionSettings {
        name: "Daily".into(),
        cadence: DigestCadence::Daily,
        time: "08:00".into(),
        scope: SubscriptionScope::All,
        projects: vec![],
        kinds: kinds.to_vec(),
    }
}

/// Records messages, or fails each send with the queued errors first.
#[derive(Default)]
struct Recorder {
    sent: Mutex<Vec<DigestEmail>>,
    failures: Mutex<Vec<SendError>>,
}

impl Mailer for Recorder {
    fn send(&self, email: &DigestEmail) -> std::result::Result<(), SendError> {
        let mut failures = self.failures.lock().unwrap();
        if !failures.is_empty() {
            return Err(failures.remove(0));
        }
        self.sent.lock().unwrap().push(email.clone());
        Ok(())
    }
}

impl Recorder {
    fn take(&self) -> Vec<DigestEmail> {
        std::mem::take(&mut self.sent.lock().unwrap())
    }
}

struct Fixture {
    db: Db,
    config: Config,
    mailer: Recorder,
    subscription: String,
}

impl Fixture {
    fn new(kinds: &[AttentionKind]) -> Self {
        let db = Db::open_in_memory().unwrap();
        db.create_ui_user(&user("ann", false, &["app"])).unwrap();
        db.create_ui_user(&user("root", true, &[])).unwrap();
        let subscription = db
            .create_attention_subscription("ann", &settings(kinds), (None, None), 20, at(0))
            .unwrap()
            .unwrap();
        Self {
            db,
            config: config(50),
            mailer: Recorder::default(),
            subscription,
        }
    }

    fn subscription(&self) -> AttentionSubscription {
        self.db
            .get_attention_subscription(&self.subscription)
            .unwrap()
            .unwrap()
    }

    /// Queues a batch due now, as the scheduler would at the run time.
    fn enqueue(&self, now: Timestamp) -> Option<String> {
        let subscription = self.subscription();
        let next = Some(now + SignedDuration::from_secs(DAY));
        self.db
            .enqueue_attention_digest(
                &subscription,
                now,
                (next, Some("UTC")),
                "ann@example.com",
                now,
            )
            .unwrap()
    }

    /// Queues and attempts a digest, returning the emails sent.
    fn run(&self, now: Timestamp) -> Vec<DigestEmail> {
        self.enqueue(now);
        deliver(&self.db, &self.config, &self.mailer, now).unwrap();
        self.mailer.take()
    }

    fn batches(&self) -> Vec<DigestBatch> {
        self.db.list_attention_digests("ann", 100).unwrap()
    }

    fn set_user(&self, user: &UiUser) {
        let current = self.db.get_ui_user(&user.id).unwrap().unwrap();
        let user = UiUser {
            revision: current.revision,
            ..user.clone()
        };
        assert!(self.db.clone().update_ui_user(&user).unwrap());
    }
}

#[test]
fn a_digest_is_sent_only_when_something_is_new_and_then_lists_everything_open() {
    let f = Fixture::new(&[AttentionKind::Decision]);
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();

    let sent = f.run(at(DAY));
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to, "ann@example.com");
    assert!(
        sent[0].subject.starts_with("1 decision needed · ArtiDezi"),
        "{}",
        sent[0].subject
    );
    assert!(
        sent[0]
            .text
            .contains("- [New] Review needed: source:a label")
    );

    // Nothing new the next day: no message, the batch is cancelled and says why.
    assert!(f.run(at(2 * DAY)).is_empty());
    let latest = &f.batches()[0];
    assert_eq!(latest.state, DigestState::Cancelled);
    assert_eq!(latest.note.as_deref(), Some("Nothing new."));

    // A new item sends a digest that also lists the old one, unmarked.
    f.db.apply_attention(
        &[decision("source:a", 0), decision("source:b", 0)],
        at(2 * DAY + 10),
    )
    .unwrap();
    let sent = f.run(at(3 * DAY));
    assert_eq!(sent.len(), 1);
    assert!(sent[0].subject.starts_with("2 decisions needed"));
    assert!(sent[0].text.contains("- Review needed: source:a label"));
    assert!(
        sent[0]
            .text
            .contains("- [New] Review needed: source:b label")
    );

    // A new revision of a delivered item counts as new.
    let mut changed = decision("source:a", 0);
    changed.reason = "question".into();
    f.db.apply_attention(
        &[changed.clone(), decision("source:b", 0)],
        at(3 * DAY + 10),
    )
    .unwrap();
    let sent = f.run(at(4 * DAY));
    assert!(
        sent[0]
            .text
            .contains("- [New] Answer needed: source:a label")
    );
    assert!(sent[0].text.contains("- Review needed: source:b label"));

    // So does a new episode after the problem ended.
    f.db.apply_attention(&[decision("source:b", 0)], at(4 * DAY + 10))
        .unwrap();
    assert!(f.run(at(5 * DAY)).is_empty());
    f.db.apply_attention(&[changed, decision("source:b", 0)], at(5 * DAY + 10))
        .unwrap();
    let sent = f.run(at(6 * DAY));
    assert!(
        sent[0]
            .text
            .contains("- [New] Answer needed: source:a label")
    );
    assert_eq!(f.subscription().last_sent_at, Some(at(6 * DAY)));
}

#[test]
fn snoozed_items_are_left_out_and_do_not_count_as_new() {
    let f = Fixture::new(&[AttentionKind::Decision]);
    f.db.apply_attention(&[decision("source:a", 0), decision("source:b", 0)], at(10))
        .unwrap();
    f.db.snooze_attention("ann", "source:a", 1, 1, None, at(20))
        .unwrap();
    let sent = f.run(at(DAY));
    assert!(!sent[0].text.contains("source:a"));
    assert!(sent[0].text.contains("source:b"));

    // Only snoozed news: nothing to send. Another user's snooze changes nothing.
    let three = [
        decision("source:a", 0),
        decision("source:b", 0),
        decision("source:c", 0),
    ];
    f.db.apply_attention(&three, at(DAY + 10)).unwrap();
    f.db.snooze_attention("ann", "source:c", 1, 1, Some(at(3 * DAY)), at(DAY + 20))
        .unwrap();
    f.db.snooze_attention("bob", "source:b", 1, 1, None, at(DAY + 20))
        .unwrap();
    assert!(f.run(at(2 * DAY)).is_empty());
    // When the snooze ends, the item is new to this subscription.
    let sent = f.run(at(4 * DAY));
    assert!(
        sent[0]
            .text
            .contains("- [New] Review needed: source:c label")
    );
}

#[test]
fn scope_kinds_and_grants_decide_what_is_included() {
    let f = Fixture::new(&[
        AttentionKind::Decision,
        AttentionKind::Stuck,
        AttentionKind::System,
    ]);
    let pool = observed("pool:p", None, AttentionKind::System, "no_worker", 0);
    let mut other = decision("source:other", 0);
    other.project = Some("other".into());
    f.db.apply_attention(
        &[
            decision("source:a", 0),
            other.clone(),
            stuck("source:s"),
            pool.clone(),
        ],
        at(10),
    )
    .unwrap();
    let sent = f.run(at(DAY));
    let text = &sent[0].text;
    assert!(text.contains("source:a") && text.contains("source:s"));
    assert!(!text.contains("source:other"), "no grant");
    assert!(
        !text.contains("pool:p"),
        "system items are for administrators"
    );
    assert!(sent[0].subject.starts_with("1 decision needed, 1 stuck"));

    // Kinds and scope narrow it further.
    let mut narrow = settings(&[AttentionKind::Stuck]);
    narrow.scope = SubscriptionScope::Except;
    narrow.projects = vec!["app".into()];
    let sub = f.subscription();
    assert!(
        f.db.update_attention_subscription(
            "ann",
            &sub.id,
            sub.version,
            &narrow,
            (None, None),
            at(DAY)
        )
        .unwrap()
    );
    f.db.apply_attention(
        &[decision("source:a2", 0), stuck("source:s2"), other.clone()],
        at(DAY + 10),
    )
    .unwrap();
    assert!(f.run(at(2 * DAY)).is_empty());

    // An administrator gets instance items and every project.
    let kinds = settings(&[AttentionKind::System, AttentionKind::Decision]);
    let root =
        f.db.create_attention_subscription("root", &kinds, (None, None), 20, at(0))
            .unwrap()
            .unwrap();
    let root = f.db.get_attention_subscription(&root).unwrap().unwrap();
    f.db.apply_attention(&[other, pool], at(2 * DAY + 10))
        .unwrap();
    f.db.enqueue_attention_digest(
        &root,
        at(3 * DAY),
        (None, Some("UTC")),
        "root@example.com",
        at(3 * DAY),
    )
    .unwrap();
    deliver(&f.db, &f.config, &f.mailer, at(3 * DAY)).unwrap();
    let sent = f.mailer.take();
    assert!(sent[0].text.contains("pool:p") && sent[0].text.contains("source:other"));
    assert!(sent[0].text.contains("\nInstance\n"));
    assert!(
        sent[0]
            .subject
            .starts_with("1 decision needed, 1 system problem")
    );
}

#[test]
fn batches_are_checked_again_before_every_attempt() {
    let f = Fixture::new(&[AttentionKind::Decision]);
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();

    // A grant revoked after the batch was queued: nothing left to say.
    f.enqueue(at(DAY));
    let mut ann = f.db.get_ui_user("ann").unwrap().unwrap();
    ann.grants.clear();
    f.set_user(&ann);
    deliver(&f.db, &f.config, &f.mailer, at(DAY)).unwrap();
    assert!(f.mailer.take().is_empty());
    assert_eq!(f.batches()[0].state, DigestState::Cancelled);

    // A disabled account.
    ann.grants = BTreeMap::from([("app".into(), UiGrant::Read)]);
    ann.disabled = true;
    f.set_user(&ann);
    f.enqueue(at(2 * DAY));
    deliver(&f.db, &f.config, &f.mailer, at(2 * DAY)).unwrap();
    assert_eq!(
        f.batches()[0].note.as_deref(),
        Some("The account is disabled.")
    );
    ann.disabled = false;
    f.set_user(&ann);

    // A paused subscription.
    f.enqueue(at(3 * DAY));
    let sub = f.subscription();
    f.db.set_attention_subscription_enabled(
        "ann",
        &sub.id,
        sub.version,
        false,
        (None, None),
        at(3 * DAY),
    )
    .unwrap();
    deliver(&f.db, &f.config, &f.mailer, at(3 * DAY)).unwrap();
    assert_eq!(
        f.batches()[0].note.as_deref(),
        Some("The subscription is paused.")
    );
    let sub = f.subscription();
    f.db.set_attention_subscription_enabled(
        "ann",
        &sub.id,
        sub.version,
        true,
        (None, None),
        at(3 * DAY),
    )
    .unwrap();

    // An address removed from configuration.
    let mut config = f.config.clone();
    let accounts = &mut config.ui_access.as_mut().unwrap().accounts;
    accounts.get_mut("ann").unwrap().email = None;
    f.enqueue(at(4 * DAY));
    deliver(&f.db, &config, &f.mailer, at(4 * DAY)).unwrap();
    assert_eq!(
        f.batches()[0].note.as_deref(),
        Some("The account has no email address.")
    );

    // A changed subscription and address rebuild the batch for the current version.
    f.enqueue(at(5 * DAY));
    let queued = f.batches()[0].clone();
    let sub = f.subscription();
    let mut renamed = settings(&[AttentionKind::Decision]);
    renamed.name = "Mornings".into();
    f.db.update_attention_subscription(
        "ann",
        &sub.id,
        sub.version,
        &renamed,
        (None, None),
        at(5 * DAY),
    )
    .unwrap();
    let mut config = f.config.clone();
    let accounts = &mut config.ui_access.as_mut().unwrap().accounts;
    accounts.get_mut("ann").unwrap().email = Some("ann@example.org".into());
    deliver(&f.db, &config, &f.mailer, at(5 * DAY)).unwrap();
    let sent = f.mailer.take();
    assert_eq!(sent[0].to, "ann@example.org");
    assert!(sent[0].text.contains("Mornings"));
    let batch = f.db.get_attention_digest(&queued.id).unwrap().unwrap();
    assert_eq!(batch.state, DigestState::Sent);
    assert_eq!(batch.subscription_version, sub.version + 1);
    assert_eq!(batch.destination, "ann@example.org");

    // A deleted subscription takes its batches and history along.
    let sub = f.subscription();
    assert!(
        f.db.delete_attention_subscription("ann", &sub.id, sub.version)
            .unwrap()
    );
    assert!(f.batches().is_empty());
    assert!(f.db.attention_deliveries(&sub.id).unwrap().is_empty());
}

/// Attempts a queued batch, running `change` once between reading and releasing the first build.
fn deliver_racing(f: &Fixture, now: Timestamp, change: impl FnOnce(&Fixture)) -> DeliveryReport {
    let mut change = Some(change);
    deliver_with(&f.db, &f.config, &f.mailer, now, &mut || {
        if let Some(change) = change.take() {
            change(f);
        }
    })
    .unwrap()
}

#[test]
fn a_subscription_deleted_while_a_digest_is_prepared_sends_nothing() {
    let f = Fixture::new(&[AttentionKind::Decision]);
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    f.enqueue(at(DAY));
    let report = deliver_racing(&f, at(DAY), |f| {
        let sub = f.subscription();
        assert!(
            f.db.delete_attention_subscription("ann", &sub.id, sub.version)
                .unwrap()
        );
    });
    assert!(f.mailer.take().is_empty());
    assert_eq!(report, DeliveryReport::default());
    assert!(f.batches().is_empty());
}

#[test]
fn a_subscription_paused_while_a_digest_is_prepared_sends_nothing() {
    let f = Fixture::new(&[AttentionKind::Decision]);
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    f.enqueue(at(DAY));
    let report = deliver_racing(&f, at(DAY), |f| {
        let sub = f.subscription();
        assert!(
            f.db.set_attention_subscription_enabled(
                "ann",
                &sub.id,
                sub.version,
                false,
                (None, None),
                at(DAY),
            )
            .unwrap()
        );
    });
    assert!(f.mailer.take().is_empty());
    assert_eq!(report.cancelled, 1);
    assert_eq!(
        f.batches()[0].note.as_deref(),
        Some("The subscription is paused.")
    );
    assert!(
        f.db.attention_deliveries(&f.subscription)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_subscription_edited_while_a_digest_is_prepared_is_built_again() {
    let f = Fixture::new(&[AttentionKind::Decision]);
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();

    // Renamed: the message sent is built from the current version.
    f.enqueue(at(DAY));
    deliver_racing(&f, at(DAY), |f| {
        let sub = f.subscription();
        let mut renamed = settings(&[AttentionKind::Decision]);
        renamed.name = "Mornings".into();
        assert!(
            f.db.update_attention_subscription(
                "ann",
                &sub.id,
                sub.version,
                &renamed,
                (None, None),
                at(DAY),
            )
            .unwrap()
        );
    });
    let sent = f.mailer.take();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].text.contains("Mornings"));
    let batch = &f.batches()[0];
    assert_eq!(batch.state, DigestState::Sent);
    assert_eq!(batch.subscription_version, f.subscription().version);

    // Narrowed to another project: the rebuilt batch has nothing to say.
    f.db.apply_attention(
        &[decision("source:a", 0), decision("source:b", 0)],
        at(DAY + 10),
    )
    .unwrap();
    f.enqueue(at(2 * DAY));
    deliver_racing(&f, at(2 * DAY), |f| {
        let sub = f.subscription();
        let mut narrowed = settings(&[AttentionKind::Decision]);
        narrowed.scope = SubscriptionScope::Only;
        narrowed.projects = vec!["other".into()];
        assert!(
            f.db.update_attention_subscription(
                "ann",
                &sub.id,
                sub.version,
                &narrowed,
                (None, None),
                at(2 * DAY),
            )
            .unwrap()
        );
    });
    assert!(f.mailer.take().is_empty());
    assert_eq!(f.batches()[0].note.as_deref(), Some("Nothing new."));
}

#[test]
fn the_cap_leaves_items_undelivered_and_they_lead_the_next_digest() {
    let mut f = Fixture::new(&[AttentionKind::Decision]);
    f.config = config(2);
    f.db.apply_attention(
        &[
            decision("source:a", 30),
            decision("source:b", 20),
            decision("source:c", 10),
        ],
        at(100),
    )
    .unwrap();
    let sent = f.run(at(DAY));
    let text = &sent[0].text;
    // Oldest first among new items; the newest is left for later.
    assert!(text.contains("source:c") && text.contains("source:b"));
    assert!(!text.contains("source:a"));
    assert!(text.contains("…and 1 more on the Attention page."));
    assert!(sent[0].subject.starts_with("3 decisions needed"));
    assert_eq!(f.db.attention_deliveries(&f.subscription).unwrap().len(), 2);

    // The left-out item is still new: it comes first, and the digest is sent.
    let sent = f.run(at(2 * DAY));
    let text = &sent[0].text;
    assert!(text.contains("- [New] Review needed: source:a label"));
    assert!(text.find("source:a").unwrap() < text.find("source:c").unwrap());
    assert!(!text.contains("source:b"));
    assert!(f.run(at(3 * DAY)).is_empty());
}

#[test]
fn never_delivered_items_come_before_revised_ones_under_a_small_cap() {
    let mut f = Fixture::new(&[AttentionKind::Decision]);
    f.config = config(1);
    // An old item is delivered, then revised every day; a younger one never fits otherwise.
    f.db.apply_attention(&[decision("source:old", 0)], at(10))
        .unwrap();
    assert_eq!(f.run(at(DAY)).len(), 1);
    let mut revised = decision("source:old", 0);
    revised.reason = "question".into();
    f.db.apply_attention(&[revised, decision("source:young", 50)], at(DAY + 10))
        .unwrap();
    let sent = f.run(at(2 * DAY));
    assert!(
        sent[0]
            .text
            .contains("- [New] Review needed: source:young label"),
        "{}",
        sent[0].text
    );
    assert!(!sent[0].text.contains("source:old label"));
    // The revised item follows the next day.
    let sent = f.run(at(3 * DAY));
    assert!(
        sent[0]
            .text
            .contains("- [New] Answer needed: source:old label")
    );
}

#[test]
fn failed_attempts_retry_with_backoff_then_fail_and_are_recorded() {
    let f = Fixture::new(&[AttentionKind::Decision]);
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    let transient = SendError {
        message: "connection refused".into(),
        permanent: false,
    };
    *f.mailer.failures.lock().unwrap() = vec![transient; 5];
    f.enqueue(at(DAY));
    let mut now = at(DAY);
    for (attempt, delay) in [60, 300, 1_800, 3_600].into_iter().enumerate() {
        let report = deliver(&f.db, &f.config, &f.mailer, now).unwrap();
        assert_eq!(report.retrying, 1);
        let batch = &f.batches()[0];
        assert_eq!(batch.attempts as usize, attempt + 1);
        assert_eq!(batch.state, DigestState::Pending);
        let next = now + SignedDuration::from_secs(delay);
        assert_eq!(batch.next_attempt_at, Some(next));
        // Not due before its time.
        let early = next - SignedDuration::from_secs(1);
        let report = deliver(&f.db, &f.config, &f.mailer, early).unwrap();
        assert_eq!(report, DeliveryReport::default());
        now = next;
    }
    assert_eq!(deliver(&f.db, &f.config, &f.mailer, now).unwrap().failed, 1);
    let batch = &f.batches()[0];
    assert_eq!((batch.state, batch.attempts), (DigestState::Failed, 5));
    let sub = f.subscription();
    assert_eq!(sub.last_error.as_deref(), Some("connection refused"));
    assert!(
        f.db.attention_deliveries(&sub.id).unwrap().is_empty(),
        "nothing was accepted"
    );

    // A permanent refusal fails at once; a later success clears the error and keeps history.
    *f.mailer.failures.lock().unwrap() = vec![SendError {
        message: "550 no such user".into(),
        permanent: true,
    }];
    f.enqueue(at(2 * DAY));
    let report = deliver(&f.db, &f.config, &f.mailer, at(2 * DAY)).unwrap();
    assert_eq!(report.failed, 1);
    assert_eq!(f.run(at(3 * DAY)).len(), 1);
    assert_eq!(f.subscription().last_error, None);
    let states: Vec<_> = f.batches().iter().map(|b| b.state).collect();
    assert_eq!(
        states,
        [DigestState::Sent, DigestState::Failed, DigestState::Failed]
    );
}

#[test]
fn runs_follow_local_time_across_daylight_saving_changes() {
    let utc = |text: &str| Timestamp::parse_rfc3339(text).unwrap();
    let next = |time: &str, after: &str| next_daily_run(time, "Europe/Sofia", utc(after));
    // Sofia moves from UTC+2 to UTC+3 at 03:00 on 2026-03-29 and back at 04:00 on 2026-10-25.
    assert_eq!(
        next("09:00", "2026-03-28T08:00:00Z"),
        Some(utc("2026-03-29T06:00:00Z"))
    );
    assert_eq!(
        next("09:00", "2026-03-29T06:00:00Z"),
        Some(utc("2026-03-30T06:00:00Z"))
    );
    // A skipped time runs after the gap; a repeated time runs once, at its first occurrence.
    assert_eq!(
        next("03:30", "2026-03-28T12:00:00Z"),
        Some(utc("2026-03-29T01:30:00Z"))
    );
    assert_eq!(
        next("03:30", "2026-10-24T12:00:00Z"),
        Some(utc("2026-10-25T00:30:00Z"))
    );
    assert_eq!(
        next("03:30", "2026-10-25T00:30:00Z"),
        Some(utc("2026-10-26T01:30:00Z"))
    );
    assert_eq!(next_daily_run("24:00", "UTC", at(0)), None);
    assert_eq!(next_daily_run("8:00", "UTC", at(0)), None);
    assert_eq!(next_daily_run("08:00", "Mars/Olympus", at(0)), None);
}

#[test]
fn downtime_sends_one_late_digest_and_time_zone_changes_reschedule() {
    let f = Fixture::new(&[AttentionKind::Decision]);
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    // The first pass computes the next run in the user's time zone.
    assert_eq!(schedule(&f.db, &f.config, at(0)).unwrap(), 0);
    assert_eq!(f.subscription().next_run_at, Some(at(8 * 3_600)));

    // Down for three days: one batch for the first missed run, then the next future run.
    let now = at(3 * DAY + 3_600);
    assert_eq!(schedule(&f.db, &f.config, now).unwrap(), 1);
    assert_eq!(schedule(&f.db, &f.config, now).unwrap(), 0);
    let batches = f.batches();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].due_at, at(8 * 3_600));
    assert_eq!(f.subscription().next_run_at, Some(at(3 * DAY + 8 * 3_600)));
    deliver(&f.db, &f.config, &f.mailer, now).unwrap();
    assert_eq!(f.mailer.take().len(), 1);

    // A new time zone moves the next run without sending anything.
    f.db.clone()
        .change_ui_timezone("ann", "Asia/Tokyo")
        .unwrap();
    assert_eq!(schedule(&f.db, &f.config, now).unwrap(), 0);
    let sub = f.subscription();
    assert_eq!(sub.next_run_timezone.as_deref(), Some("Asia/Tokyo"));
    assert_eq!(sub.next_run_at, Some(at(3 * DAY + 23 * 3_600)));

    // A paused subscription is not scheduled.
    f.db.set_attention_subscription_enabled("ann", &sub.id, sub.version, false, (None, None), now)
        .unwrap();
    assert_eq!(schedule(&f.db, &f.config, at(10 * DAY)).unwrap(), 0);
}

#[test]
fn delivery_ignores_the_automatic_work_pause() {
    let f = Fixture::new(&[AttentionKind::Decision]);
    f.db.clone().set_discovery_paused(true, "operator").unwrap();
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    schedule(&f.db, &f.config, at(0)).unwrap();
    assert_eq!(schedule(&f.db, &f.config, at(DAY)).unwrap(), 1);
    let report = deliver(&f.db, &f.config, &f.mailer, at(DAY)).unwrap();
    assert_eq!(report.sent, 1);
}

#[test]
fn untrusted_text_is_quoted_defanged_and_escaped() {
    let f = Fixture::new(&[AttentionKind::Decision]);
    let mut config = f.config.clone();
    config.instance.name = "prod\r\nBcc: someone@example.net".into();
    let mut hostile = decision("source:a", 0);
    hostile.details.untrusted_title = format!(
        "<img src=x onerror=alert(1)> Click https://evil.example/login\r\nBcc: victim@example.net \u{202E}gnp.exe www.evil.example {}",
        "x".repeat(300)
    );
    f.db.apply_attention(&[hostile], at(10)).unwrap();
    f.enqueue(at(DAY));
    deliver(&f.db, &config, &f.mailer, at(DAY)).unwrap();
    let email = f.mailer.take().remove(0);

    assert!(!email.subject.contains(['\r', '\n']), "{:?}", email.subject);
    assert!(
        email
            .subject
            .ends_with("ArtiDezi prod Bcc: someone@example.net")
    );
    for part in [&email.text, &email.html] {
        assert!(!part.contains("https://evil"));
        assert!(!part.contains("www.evil"));
        assert!(!part.contains('\u{202E}'));
        assert!(!part.contains("\r\nBcc"));
        assert!(part.contains("xxx…"), "titles are capped");
        assert!(!part.contains(&"x".repeat(200)));
    }
    assert!(email.text.contains("https[:]//evil.example/login"));
    assert!(!email.html.contains("<img"));
    assert!(email.html.contains("&lt;img src=x onerror=alert(1)&gt;"));
    assert!(
        email
            .html
            .contains(r#"href="https://artidezi.example.com/workers""#)
    );

    // The MIME message carries no injected header.
    let from = lettre::message::Mailbox::new(
        Some("ArtiDezi".into()),
        "artidezi@example.com".parse().unwrap(),
    );
    let raw = String::from_utf8(smtp::message(&from, &email).unwrap().formatted()).unwrap();
    assert!(!raw.lines().any(|line| line.starts_with("Bcc:")), "{raw}");
    assert!(raw.contains("Auto-Submitted: auto-generated"));
    let hostile = DigestEmail {
        to: "ann@example.com\r\nBcc: victim@example.net".into(),
        ..email
    };
    assert!(smtp::message(&from, &hostile).unwrap_err().permanent);
}

/// A minimal SMTP server on a local port. Replies to RCPT and to the end of DATA with `rcpt` and
/// `data`, and records each accepted message.
fn fake_smtp(rcpt: &'static str, data: &'static str) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let received = Arc::new(Mutex::new(Vec::new()));
    let store = received.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            if stream.write_all(b"220 localhost ESMTP fake\r\n").is_err() {
                continue;
            }
            let mut message = String::new();
            let mut in_data = false;
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let command = line.to_ascii_uppercase();
                let reply = if in_data {
                    if line == ".\r\n" {
                        in_data = false;
                        if data.starts_with('2') {
                            store.lock().unwrap().push(std::mem::take(&mut message));
                        }
                        Some(data)
                    } else {
                        message.push_str(&line);
                        None
                    }
                } else if command.starts_with("EHLO") || command.starts_with("HELO") {
                    Some("250 localhost")
                } else if command.starts_with("RCPT") {
                    Some(rcpt)
                } else if command.starts_with("DATA") {
                    in_data = true;
                    Some("354 go ahead")
                } else if command.starts_with("QUIT") {
                    let _ = stream.write_all(b"221 bye\r\n");
                    break;
                } else {
                    Some("250 OK")
                };
                if let Some(reply) = reply
                    && stream.write_all(format!("{reply}\r\n").as_bytes()).is_err()
                {
                    break;
                }
                line.clear();
            }
        }
    });
    (port, received)
}

fn smtp_mailer(port: u16) -> smtp::SmtpMailer {
    let mut config = config(50);
    let notifications = config.instance.notifications.as_mut().unwrap();
    let email = notifications.email.as_mut().unwrap();
    email.smtp.port = port;
    email.smtp.host = "127.0.0.1".into();
    smtp::SmtpMailer::new(email, None).unwrap()
}

fn sample() -> DigestEmail {
    DigestEmail {
        to: "ann@example.com".into(),
        subject: "1 decision needed · ArtiDezi test".into(),
        text: "plain part".into(),
        html: "<p>html part</p>".into(),
        list_id: Some("<test.artidezi.example.com>".into()),
    }
}

#[test]
fn the_list_id_names_the_instance_under_the_sender_domain() {
    assert_eq!(
        render::list_id("Main Instance (prod)", "artidezi@Example.com").as_deref(),
        Some("<main-instance-prod.artidezi.example.com>")
    );
    assert_eq!(
        render::list_id("--", "a@example.com").as_deref(),
        Some("<instance.artidezi.example.com>")
    );
    assert_eq!(render::list_id("x", "no-at-sign"), None);
    let raw = String::from_utf8(
        smtp::message(
            &lettre::message::Mailbox::new(None, "artidezi@example.com".parse().unwrap()),
            &sample(),
        )
        .unwrap()
        .formatted(),
    )
    .unwrap();
    assert!(
        raw.contains("List-Id: <test.artidezi.example.com>"),
        "{raw}"
    );
}

#[test]
fn the_smtp_transport_reports_acceptance_and_classifies_refusals() {
    let (port, received) = fake_smtp("250 OK", "250 queued");
    smtp_mailer(port).send(&sample()).unwrap();
    let raw = received.lock().unwrap().remove(0);
    assert!(raw.contains("Subject: 1 decision needed"), "{raw}");
    assert!(raw.contains("multipart/alternative"));
    assert!(raw.contains("plain part") && raw.contains("html part"));

    let (port, received) = fake_smtp("250 OK", "451 try again later");
    let error = smtp_mailer(port).send(&sample()).unwrap_err();
    assert!(!error.permanent, "{error:?}");
    assert!(received.lock().unwrap().is_empty());

    let (port, _) = fake_smtp("550 no such user", "250 queued");
    let error = smtp_mailer(port).send(&sample()).unwrap_err();
    assert!(error.permanent, "{error:?}");

    // Nobody listening: a transient failure.
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let error = smtp_mailer(closed).send(&sample()).unwrap_err();
    assert!(!error.permanent);
}

#[test]
fn a_digest_through_the_fake_server_marks_items_delivered_only_once_accepted() {
    let f = Fixture::new(&[AttentionKind::Decision]);
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    let (port, _) = fake_smtp("250 OK", "451 busy");
    f.enqueue(at(DAY));
    deliver(&f.db, &f.config, &smtp_mailer(port), at(DAY)).unwrap();
    assert!(
        f.db.attention_deliveries(&f.subscription)
            .unwrap()
            .is_empty()
    );

    let (port, received) = fake_smtp("250 OK", "250 queued");
    deliver(&f.db, &f.config, &smtp_mailer(port), at(DAY + 60)).unwrap();
    assert_eq!(received.lock().unwrap().len(), 1);
    assert_eq!(f.db.attention_deliveries(&f.subscription).unwrap().len(), 1);
    assert_eq!(f.batches()[0].state, DigestState::Sent);
}
