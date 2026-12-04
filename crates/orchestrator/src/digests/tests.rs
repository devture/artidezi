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
        ntfy: None,
    });
    let account = |email: &str| UiAccountConfig {
        display_name: "User".into(),
        initial_password_hash: String::new(),
        disabled: false,
        instance_admin: false,
        grants: BTreeMap::from([("app".into(), UiProjectGrant::Read)]),
        email: Some(email.into()),
        ntfy_topic: None,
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
        destination: DigestDestination::Email,
        cadence: DigestCadence::Daily,
        time: "08:00".into(),
        weekday: None,
        scope: SubscriptionScope::All,
        projects: vec![],
        kinds: kinds.to_vec(),
        reminder_days: None,
        only_new: false,
    }
}

/// Records messages, or fails each send with the queued errors first.
#[derive(Default)]
struct Recorder {
    sent: Mutex<Vec<DigestMessage>>,
    failures: Mutex<Vec<SendError>>,
}

impl Transport for Recorder {
    fn send(&self, message: &DigestMessage) -> std::result::Result<(), SendError> {
        let mut failures = self.failures.lock().unwrap();
        if !failures.is_empty() {
            return Err(failures.remove(0));
        }
        self.sent.lock().unwrap().push(message.clone());
        Ok(())
    }
}

impl Recorder {
    /// The emails sent since the last call; fails on a push message.
    fn take(&self) -> Vec<DigestEmail> {
        std::mem::take(&mut *self.sent.lock().unwrap())
            .into_iter()
            .map(|message| match message {
                DigestMessage::Email(email) => *email,
                DigestMessage::Ntfy(push) => panic!("expected an email, got {push:?}"),
            })
            .collect()
    }

    /// The push messages sent since the last call; fails on an email.
    fn take_ntfy(&self) -> Vec<NtfyMessage> {
        std::mem::take(&mut *self.sent.lock().unwrap())
            .into_iter()
            .map(|message| match message {
                DigestMessage::Ntfy(push) => *push,
                DigestMessage::Email(email) => panic!("expected a push, got {email:?}"),
            })
            .collect()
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
        Self::with(&settings(kinds))
    }

    fn with(settings: &SubscriptionSettings) -> Self {
        let db = Db::open_in_memory().unwrap();
        db.create_ui_user(&user("ann", false, &["app"])).unwrap();
        db.create_ui_user(&user("root", true, &[])).unwrap();
        let subscription = db
            .create_attention_subscription("ann", settings, (None, None), 20, &[], at(0))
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
            &[],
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
        f.db.create_attention_subscription("root", &kinds, (None, None), 20, &[], at(0))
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
        &[],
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
                &[],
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
                &[],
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
        assert!(part.contains("…"), "titles are capped");
        assert!(!part.contains(&"x".repeat(200)));
    }
    for part in [&email.text, &email.html] {
        assert!(part.contains("https∶//evil⋅example/login"), "{part}");
        assert!(part.contains("www⋅evil⋅"), "{part}");
    }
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

fn header<'a>(raw: &'a str, name: &str) -> Vec<&'a str> {
    let prefix = format!("{name}: ");
    raw.lines()
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.strip_prefix(prefix.as_str()))
        .collect()
}

#[test]
fn every_message_has_its_own_message_id_under_the_sender_domain_and_a_date() {
    let from = lettre::message::Mailbox::new(None, "artidezi@mail.example.com".parse().unwrap());
    let ids: Vec<String> = (0..2)
        .map(|_| {
            let raw =
                String::from_utf8(smtp::message(&from, &sample()).unwrap().formatted()).unwrap();
            assert_eq!(header(&raw, "Date").len(), 1, "{raw}");
            let ids = header(&raw, "Message-ID");
            assert_eq!(ids.len(), 1, "{raw}");
            ids[0].to_owned()
        })
        .collect();
    assert_ne!(ids[0], ids[1]);
    for id in &ids {
        let local = id
            .strip_prefix("<artidezi.")
            .and_then(|id| id.strip_suffix("@mail.example.com>"))
            .unwrap_or_else(|| panic!("{id}"));
        assert_eq!(local.len(), 32, "{id}");
        assert!(local.bytes().all(|b| b.is_ascii_hexdigit()), "{id}");
    }
}

#[test]
fn ascii_sender_names_are_sent_as_plain_or_quoted_text() {
    let long = "A".repeat(60);
    for (name, expected) in [
        (
            "ArtiDezi",
            "From: ArtiDezi <artidezi@example.com>".to_owned(),
        ),
        (
            "ArtiDezi Ops",
            "From: ArtiDezi Ops <artidezi@example.com>".to_owned(),
        ),
        (
            "ArtiDezi (main)",
            r#"From: "ArtiDezi (main)" <artidezi@example.com>"#.to_owned(),
        ),
        (
            "Ops, Inc.",
            r#"From: "Ops, Inc." <artidezi@example.com>"#.to_owned(),
        ),
        (
            r#"Say "hi" \ bye"#,
            r#"From: "Say \"hi\" \\ bye" <artidezi@example.com>"#.to_owned(),
        ),
        (
            "  Spaced   out  ",
            r#"From: "Spaced   out" <artidezi@example.com>"#.to_owned(),
        ),
        // Folded before the address when the line would be long.
        (
            long.as_str(),
            format!("From: {long}\r\n <artidezi@example.com>"),
        ),
        // Text that needs an encoded-word, or looks like one, is left to lettre.
        (
            "Adrián",
            "From: =?utf-8?b?QWRyacOhbg==?= <artidezi@example.com>".to_owned(),
        ),
        (
            "=?utf-8?q?x?=",
            "From: =?utf-8?b?PT91dGYtOD9xP3g/PQ==?= <artidezi@example.com>".to_owned(),
        ),
        // Line breaks never reach the header as they are.
        (
            "ArtiDezi\r\nBcc: victim@example.net",
            "From: =?utf-8?b?QXJ0aURlemkNCkJjYzogdmljdGltQGV4YW1wbGUubmV0?= <artidezi@example.com>"
                .to_owned(),
        ),
    ] {
        let from = lettre::message::Mailbox::new(
            Some(name.to_owned()),
            "artidezi@example.com".parse().unwrap(),
        );
        let message = smtp::message(&from, &sample()).unwrap();
        assert_eq!(
            message
                .envelope()
                .from()
                .map(ToString::to_string)
                .as_deref(),
            Some("artidezi@example.com"),
            "{name}"
        );
        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(raw.contains(&format!("{expected}\r\n")), "{name}: {raw}");
        assert!(!raw.lines().any(|line| line.starts_with("Bcc:")), "{raw}");
    }
}

#[test]
fn long_sender_names_are_folded_at_spaces() {
    let words = "Operations team ".repeat(8);
    let quoted = r#"Ops "night" \ team (main) "#.repeat(5);
    for (name, unfolded) in [
        (
            words.trim().to_owned(),
            format!("From: {} <artidezi@example.com>", words.trim()),
        ),
        (
            quoted.trim().to_owned(),
            format!(
                r#"From: "{}" <artidezi@example.com>"#,
                quoted.trim().replace('\\', r"\\").replace('"', r#"\""#)
            ),
        ),
    ] {
        let from = lettre::message::Mailbox::new(
            Some(name.clone()),
            "artidezi@example.com".parse().unwrap(),
        );
        let raw = String::from_utf8(smtp::message(&from, &sample()).unwrap().formatted()).unwrap();
        let start = raw.find("From: ").unwrap();
        let end = start + raw[start..].find("\r\nTo: ").unwrap();
        let header = &raw[start..end];
        assert!(header.contains("\r\n "), "{header}");
        for line in header.split("\r\n") {
            assert!(line.len() <= 78, "{line:?} in {header}");
            assert!(!line.trim().is_empty(), "{header}");
        }
        assert_eq!(
            header.replace("\r\n", "").replacen("From:  ", "From: ", 1),
            unfolded
        );
    }
}

#[test]
fn sender_names_fold_wherever_a_line_would_be_too_long() {
    let a = |n: usize| "A".repeat(n);
    for (name, expected) in [
        // Fits exactly: "From: " and 72 characters.
        (a(72), format!("From: {}\r\n <artidezi@example.com>", a(72))),
        // The first word moves to the next line rather than make the first one 79 characters.
        (
            a(73),
            format!("From: \r\n {}\r\n <artidezi@example.com>", a(73)),
        ),
        // Folds before both spaces, not after them.
        (
            format!("{}  B", a(71)),
            format!("From: \"{}\r\n  B\" <artidezi@example.com>", a(71)),
        ),
        (
            format!("{} B", a(70)),
            format!("From: {} B\r\n <artidezi@example.com>", a(70)),
        ),
    ] {
        let from = lettre::message::Mailbox::new(
            Some(name.clone()),
            "artidezi@example.com".parse().unwrap(),
        );
        let message = smtp::message(&from, &sample()).unwrap();
        assert_eq!(
            message
                .envelope()
                .from()
                .map(ToString::to_string)
                .as_deref(),
            Some("artidezi@example.com")
        );
        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(
            raw.contains(&format!("{expected}\r\nTo: ")),
            "{name}: {raw}"
        );
        for line in expected.split("\r\n") {
            assert!(line.len() <= 78, "{line:?}");
        }
    }
}

#[test]
fn the_smtp_transport_reports_acceptance_and_classifies_refusals() {
    let (port, received) = fake_smtp("250 OK", "250 queued");
    smtp_mailer(port).send_email(&sample()).unwrap();
    let raw = received.lock().unwrap().remove(0);
    assert!(raw.contains("Subject: 1 decision needed"), "{raw}");
    assert!(raw.contains("multipart/alternative"));
    assert!(raw.contains("plain part") && raw.contains("html part"));

    let (port, received) = fake_smtp("250 OK", "451 try again later");
    let error = smtp_mailer(port).send_email(&sample()).unwrap_err();
    assert!(!error.permanent, "{error:?}");
    assert!(received.lock().unwrap().is_empty());

    let (port, _) = fake_smtp("550 no such user", "250 queued");
    let error = smtp_mailer(port).send_email(&sample()).unwrap_err();
    assert!(error.permanent, "{error:?}");

    // Nobody listening: a transient failure.
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let error = smtp_mailer(closed).send_email(&sample()).unwrap_err();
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

fn weekly(weekday: u8) -> SubscriptionSettings {
    SubscriptionSettings {
        name: "Weekly".into(),
        cadence: DigestCadence::Weekly,
        weekday: Some(weekday),
        ..settings(&[AttentionKind::Decision])
    }
}

fn immediately() -> SubscriptionSettings {
    SubscriptionSettings {
        name: "Now".into(),
        cadence: DigestCadence::Immediate,
        ..settings(&[AttentionKind::Decision])
    }
}

fn reminding(settings: SubscriptionSettings, days: u32) -> SubscriptionSettings {
    SubscriptionSettings {
        reminder_days: Some(days),
        ..settings
    }
}

impl Fixture {
    /// Runs the scheduler and delivers what it queued, returning the emails sent.
    fn tick(&self, now: Timestamp) -> Vec<DigestEmail> {
        schedule(&self.db, &self.config, now).unwrap();
        deliver(&self.db, &self.config, &self.mailer, now).unwrap();
        self.mailer.take()
    }

    fn edit(&self, change: impl FnOnce(&mut SubscriptionSettings), now: Timestamp) {
        let sub = self.subscription();
        let mut edited = SubscriptionSettings {
            name: sub.name.clone(),
            destination: sub.destination,
            cadence: sub.cadence,
            time: sub.time.clone(),
            weekday: sub.weekday,
            scope: sub.scope,
            projects: sub.projects.clone(),
            kinds: sub.kinds.clone(),
            reminder_days: sub.reminder_days,
            only_new: sub.only_new,
        };
        change(&mut edited);
        let next = next_run((&edited).into(), sub.enabled, "UTC", now);
        assert!(
            self.db
                .update_attention_subscription(
                    "ann",
                    &sub.id,
                    sub.version,
                    &edited,
                    (next, Some("UTC")),
                    &[],
                    now
                )
                .unwrap()
        );
    }
}

#[test]
fn weekly_runs_follow_the_weekday_and_local_time_across_daylight_saving_changes() {
    let utc = |text: &str| Timestamp::parse_rfc3339(text).unwrap();
    let next = |weekday: u8, time: &str, after: &str| {
        next_weekly_run(weekday, time, "Europe/Sofia", utc(after))
    };
    // 2026-03-28 is a Saturday; Sofia moves to UTC+3 on Sunday 2026-03-29 at 03:00.
    assert_eq!(
        next(1, "09:00", "2026-03-28T08:00:00Z"),
        Some(utc("2026-03-30T06:00:00Z"))
    );
    assert_eq!(
        next(6, "09:00", "2026-03-21T07:00:00Z"),
        Some(utc("2026-03-28T07:00:00Z")),
        "a run at the same time a week later"
    );
    assert_eq!(
        next(6, "09:00", "2026-03-21T06:59:00Z"),
        Some(utc("2026-03-21T07:00:00Z"))
    );
    // A skipped time runs after the gap; a repeated time once, at its first occurrence.
    assert_eq!(
        next(7, "03:30", "2026-03-28T12:00:00Z"),
        Some(utc("2026-03-29T01:30:00Z"))
    );
    assert_eq!(
        next(7, "03:30", "2026-10-24T12:00:00Z"),
        Some(utc("2026-10-25T00:30:00Z"))
    );
    assert_eq!(
        next(7, "03:30", "2026-10-25T00:30:00Z"),
        Some(utc("2026-11-01T01:30:00Z"))
    );
    assert_eq!(next_weekly_run(0, "09:00", "UTC", at(0)), None);
    assert_eq!(next_weekly_run(8, "09:00", "UTC", at(0)), None);
    assert_eq!(next_weekly_run(1, "9:00", "UTC", at(0)), None);
    // Immediate subscriptions have no scheduled run.
    let schedule = Schedule {
        cadence: DigestCadence::Immediate,
        weekday: None,
        time: "09:00",
    };
    assert_eq!(next_run(schedule, true, "UTC", at(0)), None);
}

#[test]
fn weekly_downtime_sends_one_late_digest() {
    // at(0) is Monday 2026-01-05, 00:00 UTC.
    let f = Fixture::with(&weekly(3));
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    assert_eq!(schedule(&f.db, &f.config, at(0)).unwrap(), 0);
    let first = at(2 * DAY + 8 * 3_600);
    assert_eq!(f.subscription().next_run_at, Some(first));
    assert!(f.tick(first - SignedDuration::from_secs(1)).is_empty());

    // Down for three weeks: one batch for the first missed run, then the next future one.
    let now = at(23 * DAY);
    assert_eq!(schedule(&f.db, &f.config, now).unwrap(), 1);
    assert_eq!(schedule(&f.db, &f.config, now).unwrap(), 0);
    assert_eq!(f.batches()[0].due_at, first);
    assert_eq!(f.subscription().next_run_at, Some(at(23 * DAY + 8 * 3_600)));
    deliver(&f.db, &f.config, &f.mailer, now).unwrap();
    assert_eq!(f.mailer.take().len(), 1);
    // The next week has nothing new.
    assert!(f.tick(at(30 * DAY + 8 * 3_600)).is_empty());
    assert_eq!(f.batches()[0].note.as_deref(), Some("Nothing new."));
}

#[test]
fn immediate_digests_coalesce_items_and_are_rate_limited() {
    let f = Fixture::with(&immediately());
    let minutes = |n: i64| at(n * 60);
    assert!(f.tick(minutes(0)).is_empty());
    assert_eq!(f.subscription().next_run_at, None);

    // Something new opens a five-minute wait; items arriving meanwhile share the message.
    f.db.apply_attention(&[decision("source:a", 0)], minutes(1))
        .unwrap();
    assert!(f.tick(minutes(1)).is_empty());
    assert_eq!(f.subscription().next_run_at, Some(minutes(6)));
    let two = [decision("source:a", 0), decision("source:b", 0)];
    f.db.apply_attention(&two, minutes(3)).unwrap();
    assert!(f.tick(minutes(3)).is_empty());
    assert_eq!(f.subscription().next_run_at, Some(minutes(6)));
    assert!(f.tick(minutes(6) - SignedDuration::from_secs(1)).is_empty());
    let sent = f.tick(minutes(6));
    assert_eq!(sent.len(), 1);
    assert!(sent[0].subject.starts_with("2 decisions needed"));
    assert!(sent[0].text.contains("[New] Review needed: source:a"));
    assert!(sent[0].text.contains("[New] Review needed: source:b"));
    assert_eq!(f.subscription().next_run_at, None);
    assert!(f.tick(minutes(7)).is_empty());

    // A burst after a message waits for the rate limit and is sent as one batch.
    let four = [
        decision("source:a", 0),
        decision("source:b", 0),
        decision("source:c", 0),
        decision("source:d", 0),
    ];
    f.db.apply_attention(&four[..3], minutes(8)).unwrap();
    assert!(f.tick(minutes(8)).is_empty());
    assert_eq!(f.subscription().next_run_at, Some(minutes(36)));
    f.db.apply_attention(&four, minutes(20)).unwrap();
    assert!(f.tick(minutes(20)).is_empty());
    assert!(f.tick(minutes(35)).is_empty());
    let sent = f.tick(minutes(36));
    assert_eq!(sent.len(), 1);
    assert!(sent[0].text.contains("- Review needed: source:a"));
    assert!(sent[0].text.contains("[New] Review needed: source:c"));
    assert!(sent[0].text.contains("[New] Review needed: source:d"));

    // What was new goes away during the wait: nothing is sent.
    let mut five = four.to_vec();
    five.push(decision("source:e", 0));
    f.db.apply_attention(&five, minutes(40)).unwrap();
    assert!(f.tick(minutes(40)).is_empty());
    assert_eq!(f.subscription().next_run_at, Some(minutes(66)));
    f.db.apply_attention(&four, minutes(50)).unwrap();
    assert!(f.tick(minutes(50)).is_empty());
    assert_eq!(f.subscription().next_run_at, None);
    assert!(f.tick(minutes(70)).is_empty());
    assert_eq!(f.batches().len(), 2);
}

#[test]
fn an_immediate_wait_survives_a_restart_and_failures_count_for_the_rate_limit() {
    let f = Fixture::with(&immediately());
    let minutes = |n: i64| at(n * 60);
    f.db.apply_attention(&[decision("source:a", 0)], minutes(1))
        .unwrap();
    assert!(f.tick(minutes(1)).is_empty());
    // The wait is stored: a controller started again after it ended queues one batch at once.
    let reopened = Fixture {
        db: f.db.clone(),
        config: f.config.clone(),
        mailer: Recorder::default(),
        subscription: f.subscription.clone(),
    };
    assert_eq!(
        schedule(&reopened.db, &reopened.config, minutes(90)).unwrap(),
        1
    );
    assert_eq!(
        schedule(&reopened.db, &reopened.config, minutes(90)).unwrap(),
        0
    );
    assert_eq!(reopened.batches()[0].due_at, minutes(6));

    // A refused message holds the next one back like a sent one.
    reopened.mailer.failures.lock().unwrap().push(SendError {
        message: "550 no".into(),
        permanent: true,
    });
    deliver(
        &reopened.db,
        &reopened.config,
        &reopened.mailer,
        minutes(90),
    )
    .unwrap();
    assert_eq!(reopened.batches()[0].state, DigestState::Failed);
    assert!(reopened.tick(minutes(91)).is_empty());
    assert_eq!(reopened.subscription().next_run_at, Some(minutes(120)));
    assert_eq!(reopened.tick(minutes(120)).len(), 1);
}

#[test]
fn immediate_retries_wait_for_the_rate_limit() {
    let f = Fixture::with(&immediately());
    let minutes = |n: i64| at(n * 60);
    f.db.apply_attention(&[decision("source:a", 0)], minutes(1))
        .unwrap();
    f.tick(minutes(1));
    *f.mailer.failures.lock().unwrap() = vec![
        SendError {
            message: "connection refused".into(),
            permanent: false,
        };
        4
    ];
    // Every attempt, retries included, is at least 30 minutes after the previous one; the
    // longer backoff still applies.
    let mut now = minutes(6);
    for wait in [30, 30, 30, 60] {
        assert!(f.tick(now).is_empty());
        let next = f.batches()[0].next_attempt_at.unwrap();
        assert_eq!(next, now + SignedDuration::from_secs(wait * 60));
        assert!(f.tick(next - SignedDuration::from_secs(1)).is_empty());
        now = next;
    }
    assert_eq!(f.tick(now).len(), 1);
    assert_eq!(
        retry_delay(4, DigestCadence::Immediate),
        Some(SignedDuration::from_secs(3_600))
    );
    assert_eq!(
        retry_delay(1, DigestCadence::Daily),
        Some(SignedDuration::from_secs(60))
    );
}

#[test]
fn scheduled_reminders_list_what_stays_open_every_few_days() {
    let f = Fixture::with(&reminding(settings(&[AttentionKind::Decision]), 2));
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    let sent = f.run(at(DAY));
    assert!(!sent[0].subject.starts_with("Reminder:"));
    assert!(!f.batches()[0].reminder);

    // Not due after one day; due at the run two days after the last digest.
    assert!(f.run(at(2 * DAY)).is_empty());
    let sent = f.run(at(3 * DAY));
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0]
            .subject
            .starts_with("Reminder: 1 decision needed · ArtiDezi"),
        "{}",
        sent[0].subject
    );
    assert!(
        sent[0]
            .text
            .contains("Still open, nothing new since your last digest")
    );
    assert!(sent[0].html.contains(">Reminder: 1 decision needed</h1>"));
    assert!(sent[0].text.contains("- Review needed: source:a label"));
    assert!(!sent[0].text.contains("[New]") && !sent[0].html.contains(">New</span>"));
    let batch = &f.batches()[0];
    assert!(batch.reminder && batch.state == DigestState::Sent);
    assert_eq!(batch.new_items, 0);
    // The reminder counts as the last digest.
    assert!(f.run(at(4 * DAY)).is_empty());

    // A digest for something new resets the reminder clock.
    f.db.apply_attention(
        &[decision("source:a", 0), decision("source:b", 0)],
        at(4 * DAY + 10),
    )
    .unwrap();
    let sent = f.run(at(5 * DAY));
    assert!(sent[0].subject.starts_with("2 decisions needed"));
    assert!(sent[0].text.contains("[New] Review needed: source:b"));
    assert!(f.run(at(6 * DAY)).is_empty());
    let sent = f.run(at(7 * DAY));
    assert!(sent[0].subject.starts_with("Reminder: 2 decisions needed"));

    // Snoozed items are not reminded about; with nothing else open, nothing is sent.
    f.db.snooze_attention("ann", "source:a", 1, 1, None, at(7 * DAY + 10))
        .unwrap();
    let sent = f.run(at(9 * DAY));
    assert!(sent[0].text.contains("source:b") && !sent[0].text.contains("source:a"));
    f.db.snooze_attention("ann", "source:b", 1, 1, None, at(9 * DAY + 10))
        .unwrap();
    assert!(f.run(at(11 * DAY)).is_empty());
    assert_eq!(f.batches()[0].note.as_deref(), Some("Nothing new."));

    // Nothing open: nothing is sent.
    f.db.apply_attention(&[], at(12 * DAY)).unwrap();
    assert!(f.run(at(13 * DAY)).is_empty());

    // Without reminders, a subscription stays quiet while nothing is new.
    let quiet = Fixture::new(&[AttentionKind::Decision]);
    quiet
        .db
        .apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    assert_eq!(quiet.run(at(DAY)).len(), 1);
    for day in 2..10 {
        assert!(quiet.run(at(day * DAY)).is_empty());
    }
}

#[test]
fn a_run_caught_up_after_downtime_sends_an_overdue_reminder() {
    // at(0) is Monday 2026-01-05; reminders every 14 days on a Monday 08:00 weekly digest.
    let f = Fixture::with(&reminding(weekly(1), 14));
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    schedule(&f.db, &f.config, at(10)).unwrap();
    assert_eq!(f.tick(at(8 * 3_600)).len(), 1);
    assert_eq!(f.subscription().next_run_at, Some(at(7 * DAY + 8 * 3_600)));

    // Down from before the January 12 run until Tuesday February 3: the late run reminds.
    let sent = f.tick(at(29 * DAY));
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].subject.starts_with("Reminder:"),
        "{}",
        sent[0].subject
    );
    assert_eq!(f.batches()[0].due_at, at(7 * DAY + 8 * 3_600));
    assert_eq!(f.subscription().next_run_at, Some(at(35 * DAY + 8 * 3_600)));
    // The reminder counts as the last digest: the next is due at the first run 14 days on.
    assert!(f.tick(at(35 * DAY + 8 * 3_600)).is_empty());
    assert!(f.tick(at(42 * DAY + 8 * 3_600)).is_empty());
    assert_eq!(f.tick(at(49 * DAY + 8 * 3_600)).len(), 1);
}

#[test]
fn immediate_reminders_are_queued_when_due_and_only_when_something_is_open() {
    let f = Fixture::with(&reminding(immediately(), 1));
    let minutes = |n: i64| at(n * 60);
    f.db.apply_attention(&[decision("source:a", 0)], minutes(1))
        .unwrap();
    f.tick(minutes(1));
    assert_eq!(f.tick(minutes(6)).len(), 1);
    assert!(
        f.tick(minutes(6) + SignedDuration::from_secs(DAY - 1))
            .is_empty()
    );
    let sent = f.tick(minutes(6) + SignedDuration::from_secs(DAY));
    assert_eq!(sent.len(), 1);
    assert!(sent[0].subject.starts_with("Reminder: 1 decision needed"));

    // Nothing open: no batch is even queued.
    f.db.apply_attention(&[], minutes(7) + SignedDuration::from_secs(DAY))
        .unwrap();
    let batches = f.batches().len();
    assert!(
        f.tick(minutes(6) + SignedDuration::from_secs(3 * DAY))
            .is_empty()
    );
    assert_eq!(f.batches().len(), batches);
}

#[test]
fn reminders_and_cadences_are_checked_again_before_every_attempt() {
    // A reminder turned off after its batch was queued: nothing is sent.
    let f = Fixture::with(&reminding(settings(&[AttentionKind::Decision]), 1));
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    assert_eq!(f.run(at(DAY)).len(), 1);
    f.enqueue(at(2 * DAY));
    deliver_racing(&f, at(2 * DAY), |f| {
        f.edit(|s| s.reminder_days = None, at(2 * DAY));
    });
    assert!(f.mailer.take().is_empty());
    assert_eq!(f.batches()[0].note.as_deref(), Some("Nothing new."));

    // An immediate batch, paused while it is prepared, sends nothing.
    let f = Fixture::with(&immediately());
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    f.tick(at(10));
    assert_eq!(schedule(&f.db, &f.config, at(400)).unwrap(), 1);
    let report = deliver_racing(&f, at(400), |f| {
        let sub = f.subscription();
        f.db.set_attention_subscription_enabled(
            "ann",
            &sub.id,
            sub.version,
            false,
            (None, None),
            at(400),
        )
        .unwrap();
    });
    assert_eq!(report.cancelled, 1);
    assert!(f.mailer.take().is_empty());

    // A weekly subscription switched to immediate while prepared is built again and sent.
    let f = Fixture::with(&weekly(1));
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    f.enqueue(at(DAY));
    deliver_racing(&f, at(DAY), |f| {
        f.edit(
            |s| {
                s.cadence = DigestCadence::Immediate;
                s.weekday = None;
                s.name = "Now".into();
            },
            at(DAY),
        );
    });
    let sent = f.mailer.take();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].text.contains("Now"));
    assert_eq!(
        f.batches()[0].subscription_version,
        f.subscription().version
    );
    // Switching cadence drops the old scheduled run.
    assert_eq!(f.subscription().next_run_at, None);
}

#[test]
fn scheduled_runs_remind_even_if_the_last_digest_went_out_late() {
    let f = Fixture::with(&reminding(settings(&[AttentionKind::Decision]), 1));
    let mut sub = f.subscription();
    assert!(
        !reminder_due(&sub, at(10 * DAY)),
        "never sent: nothing to remind of"
    );
    // Sent a few minutes, or after downtime some hours, after the 08:00 run.
    sub.last_sent_at = Some(at(8 * 3_600 + 300));
    assert!(reminder_due(&sub, at(DAY + 8 * 3_600)));
    sub.last_sent_at = Some(at(15 * 3_600));
    assert!(reminder_due(&sub, at(DAY + 8 * 3_600)));
    assert!(!reminder_due(&sub, at(8 * 3_600 + 12 * 3_600)));
    // Immediate subscriptions remind exactly when the interval has passed.
    sub.cadence = DigestCadence::Immediate;
    assert!(!reminder_due(&sub, at(DAY + 15 * 3_600 - 1)));
    assert!(reminder_due(&sub, at(DAY + 15 * 3_600)));
    sub.reminder_days = None;
    assert!(!reminder_due(&sub, at(30 * DAY)));
}

#[test]
fn a_retry_queued_before_switching_to_immediate_waits_for_the_rate_limit() {
    for before in [settings(&[AttentionKind::Decision]), weekly(1)] {
        let f = Fixture::with(&before);
        f.db.apply_attention(&[decision("source:a", 0)], at(10))
            .unwrap();
        *f.mailer.failures.lock().unwrap() = vec![SendError {
            message: "connection refused".into(),
            permanent: false,
        }];
        // A scheduled digest fails and queues its retry a minute later.
        assert!(f.run(at(DAY)).is_empty());
        let retry = f.batches()[0].next_attempt_at.unwrap();
        assert_eq!(retry, at(DAY) + SignedDuration::from_secs(60));

        f.edit(
            |s| {
                s.cadence = DigestCadence::Immediate;
                s.weekday = None;
            },
            at(DAY + 30),
        );
        // The retry now waits until 30 minutes after the failure, then sends.
        deliver(&f.db, &f.config, &f.mailer, retry).unwrap();
        assert!(f.mailer.take().is_empty());
        let allowed = at(DAY) + SignedDuration::from_secs(IMMEDIATE_INTERVAL_SECONDS);
        assert_eq!(f.batches()[0].next_attempt_at, Some(allowed));
        deliver(
            &f.db,
            &f.config,
            &f.mailer,
            allowed - SignedDuration::from_secs(1),
        )
        .unwrap();
        assert!(f.mailer.take().is_empty());
        deliver(&f.db, &f.config, &f.mailer, allowed).unwrap();
        assert_eq!(f.mailer.take().len(), 1);
    }
}

#[test]
fn people_items_reach_only_subscriptions_that_include_them_and_link_to_the_forge() {
    // A subscription made before the kind existed lists decisions and stuck items only.
    let f = Fixture::new(&[AttentionKind::Decision, AttentionKind::Stuck]);
    let mut issue = observed(
        "people:app/app#7",
        Some("app"),
        AttentionKind::People,
        "new_issue",
        0,
    );
    issue.details.forge_url = Some("https://code.example.org/org/app/issues/7".into());
    f.db.apply_attention(&[issue.clone()], at(10)).unwrap();
    assert!(f.run(at(DAY)).is_empty(), "nothing it asked for is open");

    let sub = f.subscription();
    let with_people = settings(&[AttentionKind::Decision, AttentionKind::People]);
    assert!(
        f.db.update_attention_subscription(
            "ann",
            &sub.id,
            sub.version,
            &with_people,
            (None, None),
            &[],
            at(DAY)
        )
        .unwrap()
    );
    f.db.apply_attention(&[issue, decision("source:a", 0)], at(DAY + 10))
        .unwrap();
    let sent = f.run(at(2 * DAY));
    assert!(
        sent[0]
            .subject
            .starts_with("1 decision needed, 1 from people"),
        "{}",
        sent[0].subject
    );
    assert!(sent[0].text.contains("New issue: people:app/app#7 label"));
    assert!(
        sent[0]
            .text
            .contains("\n  https://code.example.org/org/app/issues/7\n")
    );
    assert!(sent[0].html.contains("#efe9fb"), "its own pill colour");
}

/// The test configuration with an ntfy server and a topic for `ann`, listing at most `cap` items.
fn ntfy_config(cap: u32) -> Config {
    let mut config = config(50);
    config.instance.notifications.as_mut().unwrap().ntfy =
        Some(artidezi_config::model::NtfyNotifications {
            base_url: "https://ntfy.example.com".into(),
            token_ref: Some("ntfy-token".into()),
            username: None,
            password_ref: None,
            max_items_per_message: cap,
            timeout_seconds: 5,
        });
    let accounts = &mut config.ui_access.as_mut().unwrap().accounts;
    accounts.get_mut("ann").unwrap().ntfy_topic = Some("artidezi-ann".into());
    config
}

fn pushed(kinds: &[AttentionKind]) -> SubscriptionSettings {
    SubscriptionSettings {
        name: "Phone".into(),
        destination: DigestDestination::Ntfy,
        ..settings(kinds)
    }
}

fn ntfy_fixture(settings: &SubscriptionSettings, cap: u32) -> Fixture {
    let mut f = Fixture::with(settings);
    f.config = ntfy_config(cap);
    f
}

#[test]
fn an_ntfy_subscription_pushes_a_compact_message_to_the_accounts_topic() {
    let f = ntfy_fixture(
        &pushed(&[AttentionKind::Decision, AttentionKind::Stuck]),
        10,
    );
    let mut stuck_one = stuck("source:b");
    stuck_one.details.untrusted_title = "See https://evil.example/x and **bold** [link](x)".into();
    f.db.apply_attention(&[decision("source:a", 0), stuck_one], at(10))
        .unwrap();
    f.enqueue(at(DAY));
    deliver(&f.db, &f.config, &f.mailer, at(DAY)).unwrap();
    let pushes = f.mailer.take_ntfy();
    assert_eq!(pushes.len(), 1);
    let push = &pushes[0];
    assert_eq!(push.topic, "artidezi-ann");
    // The count first, like the email subject; everything is new, so no new count.
    assert_eq!(
        push.title,
        format!("2 need attention · ArtiDezi {}", f.config.instance.name)
    );
    // Tapping opens the Attention page; the one button opens the settings.
    assert_eq!(push.click, "https://artidezi.example.com/attention");
    assert_eq!(push.actions.len(), 1);
    assert_eq!(
        (push.actions[0].label, push.actions[0].url.as_str()),
        (
            "Settings",
            "https://artidezi.example.com/account#notifications"
        )
    );
    // A review is not urgent: default priority. Markdown stays off and links in forge text are
    // defanged.
    assert_eq!(push.priority, 3);
    assert!(!push.markdown);
    assert!(
        push.message
            .starts_with("1 decision needed, 1 stuck · Phone\n\napp:\n"),
        "{}",
        push.message
    );
    // All new: no markers. Ages read like email.
    assert!(
        push.message
            .contains("• Review needed: source:a label “Title of source:a” · open 1 day\n"),
        "{}",
        push.message
    );
    assert!(!push.message.contains("[New]"));
    assert!(
        push.message.contains("https∶//evil⋅example/x"),
        "{}",
        push.message
    );
    assert!(!push.message.contains("https://evil"));
    let batch = &f.batches()[0];
    assert_eq!(
        (batch.state, batch.destination.as_str()),
        (DigestState::Sent, "ntfy:artidezi-ann")
    );
    assert_eq!(f.db.attention_deliveries(&f.subscription).unwrap().len(), 2);

    // The JSON ntfy receives: no Markdown, a view action and the click URL.
    let json: serde_json::Value = serde_json::to_value(push).unwrap();
    assert_eq!(json["markdown"], false);
    assert_eq!(json["actions"][0]["action"], "view");
    assert_eq!(json["actions"][0]["label"], "Settings");
    assert_eq!(json["tags"][0], "bell");
}

#[test]
fn push_reminders_are_low_priority_and_say_so() {
    let f = ntfy_fixture(&reminding(pushed(&[AttentionKind::Stuck]), 1), 10);
    f.db.apply_attention(&[stuck("source:a")], at(10)).unwrap();
    f.enqueue(at(DAY));
    deliver(&f.db, &f.config, &f.mailer, at(DAY)).unwrap();
    let first = f.mailer.take_ntfy().remove(0);
    // Only stuck and people items: default priority.
    assert_eq!(first.priority, 3);
    f.enqueue(at(2 * DAY));
    deliver(&f.db, &f.config, &f.mailer, at(2 * DAY)).unwrap();
    let reminder = f.mailer.take_ntfy().remove(0);
    assert_eq!(
        reminder.title,
        format!(
            "Reminder: 1 still needs attention · ArtiDezi {}",
            f.config.instance.name
        )
    );
    assert!(
        reminder
            .message
            .starts_with("Still open, nothing new · 1 stuck · Phone")
    );
    assert!(!reminder.message.contains("[New]"));
    assert_eq!(
        (reminder.priority, reminder.tags.as_slice()),
        (2, &["repeat"][..])
    );
}

#[test]
fn push_messages_mark_new_items_only_among_older_ones_and_rate_questions_high() {
    let f = ntfy_fixture(&pushed(&[AttentionKind::Decision]), 10);
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    f.enqueue(at(DAY));
    deliver(&f.db, &f.config, &f.mailer, at(DAY)).unwrap();
    assert!(!f.mailer.take_ntfy()[0].message.contains("[New]"));

    // A question arrives next to the review already sent.
    let mut question = decision("source:b", 0);
    question.reason = "question".into();
    f.db.apply_attention(&[decision("source:a", 0), question], at(DAY + 10))
        .unwrap();
    f.enqueue(at(2 * DAY));
    deliver(&f.db, &f.config, &f.mailer, at(2 * DAY)).unwrap();
    let push = f.mailer.take_ntfy().remove(0);
    assert_eq!(
        push.title,
        format!(
            "2 need attention (1 new) · ArtiDezi {}",
            f.config.instance.name
        )
    );
    assert!(
        push.message.contains("\n• [New] Answer needed: source:b"),
        "{}",
        push.message
    );
    assert!(
        push.message.contains("\n• Review needed: source:a"),
        "{}",
        push.message
    );
    // A new question waits for an answer: high priority.
    assert_eq!(push.priority, 4);
}

#[test]
fn push_messages_mark_new_items_whenever_the_title_counts_them() {
    // Only the new item fits; the older one is cut, but the title still says "(1 new)".
    let f = ntfy_fixture(&pushed(&[AttentionKind::Decision]), 1);
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    f.enqueue(at(DAY));
    deliver(&f.db, &f.config, &f.mailer, at(DAY)).unwrap();
    f.mailer.take_ntfy();
    f.db.apply_attention(
        &[decision("source:a", 0), decision("source:b", 0)],
        at(DAY + 10),
    )
    .unwrap();
    f.enqueue(at(2 * DAY));
    deliver(&f.db, &f.config, &f.mailer, at(2 * DAY)).unwrap();
    let push = f.mailer.take_ntfy().remove(0);
    assert!(
        push.title.starts_with("2 need attention (1 new) · "),
        "{}",
        push.title
    );
    assert!(
        push.message.contains("\n• [New] Review needed: source:b"),
        "{}",
        push.message
    );
    assert!(!push.message.contains("source:a"), "{}", push.message);
}

#[test]
fn push_messages_cut_what_does_not_fit_and_leave_it_undelivered() {
    // The item cap.
    let f = ntfy_fixture(&pushed(&[AttentionKind::Decision]), 2);
    let items: Vec<_> = (0..5)
        .map(|n| decision(&format!("source:{n}"), n))
        .collect();
    f.db.apply_attention(&items, at(10)).unwrap();
    f.enqueue(at(DAY));
    deliver(&f.db, &f.config, &f.mailer, at(DAY)).unwrap();
    let push = f.mailer.take_ntfy().remove(0);
    assert!(
        push.title.starts_with("5 need attention · "),
        "{}",
        push.title
    );
    assert!(
        push.message.ends_with("…and 3 more on the Attention page."),
        "{}",
        push.message
    );
    assert_eq!(f.db.attention_deliveries(&f.subscription).unwrap().len(), 2);
    assert_eq!(f.batches()[0].items, 2);

    // The size limit: long titles of many items stay under ntfy's limit, the rest are counted.
    let f = ntfy_fixture(&pushed(&[AttentionKind::Decision]), 50);
    let items: Vec<_> = (0..50)
        .map(|n| {
            let mut item = decision(&format!("source:{n:02}"), n);
            item.details.untrusted_title = "x".repeat(500);
            item.details.label = format!("{} #{n}", "owner/repository".repeat(4));
            item
        })
        .collect();
    // The newest, selected last, is a question; it does not fit, so it does not raise the
    // priority of a message that does not show it.
    let mut items = items;
    items[49].reason = "question".into();
    f.db.apply_attention(&items, at(100)).unwrap();
    f.enqueue(at(DAY));
    deliver(&f.db, &f.config, &f.mailer, at(DAY)).unwrap();
    let push = f.mailer.take_ntfy().remove(0);
    assert!(
        push.message.len() <= push::PUSH_BODY_LIMIT,
        "{}",
        push.message.len()
    );
    let shown = push.message.matches("\n• ").count();
    assert_eq!(push.priority, 3);
    assert!(shown > 5 && shown < 50, "{shown}");
    assert!(
        push.message
            .ends_with(&format!("…and {} more on the Attention page.", 50 - shown))
    );
    // Titles are capped shorter than in email.
    assert!(
        push.message
            .contains(&format!("“{}…”", "x".repeat(push::PUSH_TITLE_LIMIT)))
    );
    let delivered = f.db.attention_deliveries(&f.subscription).unwrap();
    assert_eq!(delivered.len(), shown);
    // The oldest, selected first, are the ones shown; the next push leads with the rest.
    assert!(delivered.iter().any(|item| item.subject == "source:00"));
    assert!(!delivered.iter().any(|item| item.subject == "source:49"));
}

#[test]
fn a_subscription_whose_destination_went_away_is_not_sent() {
    // The topic is removed from the account: the batch is cancelled and the scheduler queues
    // nothing more.
    let mut f = ntfy_fixture(&pushed(&[AttentionKind::Decision]), 10);
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    f.enqueue(at(DAY));
    let accounts = &mut f.config.ui_access.as_mut().unwrap().accounts;
    accounts.get_mut("ann").unwrap().ntfy_topic = None;
    deliver(&f.db, &f.config, &f.mailer, at(DAY)).unwrap();
    assert!(f.mailer.take_ntfy().is_empty());
    let batch = &f.batches()[0];
    assert_eq!(
        (batch.state, batch.note.as_deref()),
        (
            DigestState::Cancelled,
            Some("The account has no ntfy topic.")
        )
    );
    assert_eq!(
        DestinationStatus::of(&f.config, "ann").unavailable(DigestDestination::Ntfy),
        Some(Unavailable::NoTopic)
    );
    // ntfy off on the instance.
    f.config = config(50);
    assert_eq!(
        recipient(&f.config, "ann", DigestDestination::Ntfy),
        Err(Unavailable::NtfyOff)
    );
    assert_eq!(
        DestinationStatus::of(&f.config, "ann").available(),
        [DigestDestination::Email]
    );
    // An unknown destination, written by a newer controller, is never guessed.
    assert_eq!(
        recipient(&f.config, "ann", DigestDestination::Unknown),
        Err(Unavailable::UnknownDestination)
    );
}

#[test]
fn switching_a_pending_batch_to_ntfy_sends_it_there() {
    let f = ntfy_fixture(&settings(&[AttentionKind::Decision]), 10);
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    f.enqueue(at(DAY));
    f.edit(
        |settings| settings.destination = DigestDestination::Ntfy,
        at(DAY),
    );
    deliver(&f.db, &f.config, &f.mailer, at(DAY)).unwrap();
    assert_eq!(f.mailer.take_ntfy()[0].topic, "artidezi-ann");
    assert_eq!(f.batches()[0].destination, "ntfy:artidezi-ann");
}

#[test]
fn transports_route_each_message_to_its_destination() {
    let email = Arc::new(Recorder::default());
    let ntfy = Arc::new(Recorder::default());
    struct Shared(Arc<Recorder>);
    impl Transport for Shared {
        fn send(&self, message: &DigestMessage) -> std::result::Result<(), SendError> {
            self.0.send(message)
        }
    }
    let transports = Transports {
        email: Some(Box::new(Shared(email.clone()))),
        ntfy: None,
    };
    transports
        .send(&DigestMessage::Email(Box::new(sample())))
        .unwrap();
    assert_eq!(email.take().len(), 1);
    let push = DigestMessage::Ntfy(Box::new(sample_push()));
    let error = transports.send(&push).unwrap_err();
    assert!(error.permanent && error.message.contains("ntfy is not set up"));
    let transports = Transports {
        email: None,
        ntfy: Some(Box::new(Shared(ntfy.clone()))),
    };
    transports.send(&push).unwrap();
    assert_eq!(ntfy.take_ntfy().len(), 1);
}

fn sample_push() -> NtfyMessage {
    NtfyMessage {
        topic: "artidezi-ann".into(),
        title: "1 needs attention · ArtiDezi test".into(),
        message: "1 decision needed · Phone".into(),
        priority: 4,
        tags: vec!["bell"],
        click: "https://artidezi.example.com/attention".into(),
        actions: vec![],
        markdown: false,
    }
}

/// One request the fake ntfy server received.
#[derive(Debug)]
struct Received {
    request_line: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Received {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// A minimal HTTP server answering each request with the next of `replies` (status and body),
/// then 200. Returns its port and what it received.
fn fake_ntfy(replies: Vec<(u16, &'static str)>) -> (u16, Arc<Mutex<Vec<Received>>>) {
    fake_ntfy_raw(
        replies
            .into_iter()
            .map(|(status, reply)| {
                let extra = if status == 302 {
                    "Location: http://127.0.0.1:9/elsewhere\r\n"
                } else {
                    ""
                };
                format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{reply}",
                    reply.len()
                )
            })
            .collect(),
    )
}

/// [`fake_ntfy`] with each response written as given, then closed.
fn fake_ntfy_raw(replies: Vec<String>) -> (u16, Arc<Mutex<Vec<Received>>>) {
    use std::io::Read as _;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let received = Arc::new(Mutex::new(Vec::new()));
    let store = received.clone();
    std::thread::spawn(move || {
        let mut replies = replies.into_iter();
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut headers = Vec::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                let (key, value) = line.split_once(':').unwrap();
                headers.push((key.trim().to_owned(), value.trim().to_owned()));
            }
            let length: usize = headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, value)| value.parse().unwrap());
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            store.lock().unwrap().push(Received {
                request_line: request_line.trim_end().to_owned(),
                headers,
                body: String::from_utf8(body).unwrap(),
            });
            let reply = replies.next().unwrap_or_else(|| {
                "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n{\"id\":\"x\"}"
                    .into()
            });
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    (port, received)
}

fn ntfy_client(port: u16, credentials: ntfy::NtfyCredentials) -> ntfy::NtfyClient {
    let config = ntfy_config(10);
    let mut settings = config.instance.notifications.unwrap().ntfy.unwrap();
    settings.base_url = format!("http://127.0.0.1:{port}/");
    ntfy::NtfyClient::new(&settings, credentials).unwrap()
}

#[test]
fn the_ntfy_transport_publishes_json_with_credentials_and_classifies_refusals() {
    let (port, received) = fake_ntfy(vec![]);
    let client = ntfy_client(port, ntfy::NtfyCredentials::Token("tk_secret\n".into()));
    client.publish(&sample_push()).unwrap();
    let request = received.lock().unwrap().remove(0);
    assert_eq!(request.request_line, "POST / HTTP/1.1");
    assert_eq!(request.header("authorization"), Some("Bearer tk_secret"));
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert!(
        request
            .header("user-agent")
            .unwrap()
            .starts_with("ArtiDezi/")
    );
    let json: serde_json::Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(json["topic"], "artidezi-ann");
    assert_eq!(json["title"], "1 needs attention · ArtiDezi test");
    assert_eq!(json["priority"], 4);
    assert_eq!(json["markdown"], false);
    assert_eq!(json["click"], "https://artidezi.example.com/attention");
    // The token stays out of debug output.
    assert!(!format!("{client:?}").contains("tk_secret"));
    // So does the topic: its name is enough to read it where the server lets anyone read.
    assert!(!format!("{:?}", sample_push()).contains("artidezi-ann"));

    let (port, received) = fake_ntfy(vec![]);
    ntfy_client(
        port,
        ntfy::NtfyCredentials::Basic {
            username: "artidezi".into(),
            password: "pa:ss\n".into(),
        },
    )
    .publish(&sample_push())
    .unwrap();
    // base64("artidezi:pa:ss")
    assert_eq!(
        received.lock().unwrap()[0].header("authorization"),
        Some("Basic YXJ0aWRlemk6cGE6c3M=")
    );

    // Rejected credentials or a forbidden topic need the operator; ntfy's explanation is kept.
    for (status, body) in [
        (401, r#"{"code":40101,"http":401,"error":"unauthorized"}"#),
        (403, r#"{"code":40301,"http":403,"error":"forbidden"}"#),
        (400, "not json"),
        // A redirect is not followed, so credentials never reach another host.
        (302, ""),
    ] {
        let (port, received) = fake_ntfy(vec![(status, body)]);
        let error = ntfy_client(port, ntfy::NtfyCredentials::Token("tk".into()))
            .publish(&sample_push())
            .unwrap_err();
        assert!(error.permanent, "{status}: {error:?}");
        assert!(
            error.message.contains(&format!("HTTP {status}")),
            "{error:?}"
        );
        assert_eq!(received.lock().unwrap().len(), 1);
        if status == 401 {
            assert!(
                error.message.ends_with("(HTTP 401: unauthorized)"),
                "{error:?}"
            );
        }
    }
    // A success without ntfy's reply is not a publication: a sign-in page or another site on a
    // wrong host name answers 200 too.
    for body in ["<html>Sign in</html>", "{}", r#"{"id":""}"#] {
        let (port, _) = fake_ntfy(vec![(200, body)]);
        let error = ntfy_client(port, ntfy::NtfyCredentials::Token("tk".into()))
            .publish(&sample_push())
            .unwrap_err();
        assert!(error.permanent, "{body}: {error:?}");
        assert!(
            error.message.contains("without an ntfy message ID"),
            "{error:?}"
        );
    }
    // ntfy's reply repeats the message, so a long one is still read.
    let long = format!(r#"{{"id":"x","message":"{}"}}"#, "x".repeat(60_000));
    let (port, _) = fake_ntfy_raw(vec![format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{long}",
        long.len()
    )]);
    ntfy_client(port, ntfy::NtfyCredentials::Token("tk".into()))
        .publish(&sample_push())
        .unwrap();
    // A success far longer than any ntfy reply is another site's page.
    let page = format!("<html>{}</html>", "x".repeat(70_000));
    let (port, _) = fake_ntfy_raw(vec![format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
        page.len()
    )]);
    let error = ntfy_client(port, ntfy::NtfyCredentials::Token("tk".into()))
        .publish(&sample_push())
        .unwrap_err();
    assert!(error.permanent, "{error:?}");
    assert!(
        error.message.contains("without an ntfy message ID"),
        "{error:?}"
    );
    // A success whose reply breaks off: ntfy answers only after publishing, so the message is
    // sent, and sending it again would push it twice.
    let (port, received) = fake_ntfy_raw(vec![
        "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"id\":".into(),
    ]);
    ntfy_client(port, ntfy::NtfyCredentials::Token("tk".into()))
        .publish(&sample_push())
        .unwrap();
    assert_eq!(received.lock().unwrap().len(), 1);
    // Rate limits and server errors pass.
    for status in [429, 500, 503] {
        let (port, _) = fake_ntfy(vec![(status, "{}")]);
        let error = ntfy_client(port, ntfy::NtfyCredentials::Token("tk".into()))
            .publish(&sample_push())
            .unwrap_err();
        assert!(!error.permanent, "{status}");
    }
    // Nobody listening: a transient failure.
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let error = ntfy_client(closed, ntfy::NtfyCredentials::Token("tk".into()))
        .publish(&sample_push())
        .unwrap_err();
    assert!(!error.permanent);
    assert!(error.message.contains("could not be reached"));
}

#[test]
fn a_push_through_the_fake_server_is_retried_and_records_failures() {
    let f = ntfy_fixture(&pushed(&[AttentionKind::Decision]), 10);
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    let (port, received) = fake_ntfy(vec![(503, r#"{"error":"busy"}"#)]);
    let client = ntfy_client(port, ntfy::NtfyCredentials::Token("tk".into()));
    f.enqueue(at(DAY));
    let report = deliver(&f.db, &f.config, &client, at(DAY)).unwrap();
    assert_eq!(report.retrying, 1);
    assert!(
        f.db.attention_deliveries(&f.subscription)
            .unwrap()
            .is_empty()
    );
    let subscription = f.subscription();
    assert!(
        subscription
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("HTTP 503: busy")),
        "{subscription:?}"
    );
    let batch = &f.batches()[0];
    assert_eq!((batch.state, batch.attempts), (DigestState::Pending, 1));
    assert_eq!(batch.next_attempt_at, Some(at(DAY + 60)));

    // The retry is built again and accepted: the item counts as delivered, the error clears.
    let report = deliver(&f.db, &f.config, &client, at(DAY + 60)).unwrap();
    assert_eq!(report.sent, 1);
    assert_eq!(received.lock().unwrap().len(), 2);
    assert_eq!(f.db.attention_deliveries(&f.subscription).unwrap().len(), 1);
    assert_eq!(f.subscription().last_error, None);

    // A refusal for good fails the batch without retries.
    f.db.apply_attention(
        &[decision("source:a", 0), decision("source:b", 5)],
        at(DAY + 100),
    )
    .unwrap();
    let (port, _) = fake_ntfy(vec![(403, r#"{"error":"forbidden"}"#)]);
    let client = ntfy_client(port, ntfy::NtfyCredentials::Token("tk".into()));
    f.enqueue(at(2 * DAY));
    let report = deliver(&f.db, &f.config, &client, at(2 * DAY)).unwrap();
    assert_eq!(report.failed, 1);
    assert_eq!(f.batches()[0].state, DigestState::Failed);
}

#[test]
fn immediate_push_subscriptions_keep_the_rate_limit() {
    let f = ntfy_fixture(
        &SubscriptionSettings {
            destination: DigestDestination::Ntfy,
            ..immediately()
        },
        10,
    );
    f.db.apply_attention(&[decision("source:a", 0)], at(0))
        .unwrap();
    // Something new: the coalescing wait, then one push.
    schedule(&f.db, &f.config, at(10)).unwrap();
    assert_eq!(
        schedule(&f.db, &f.config, at(10 + IMMEDIATE_COALESCE_SECONDS)).unwrap(),
        1
    );
    deliver(
        &f.db,
        &f.config,
        &f.mailer,
        at(10 + IMMEDIATE_COALESCE_SECONDS),
    )
    .unwrap();
    assert_eq!(f.mailer.take_ntfy().len(), 1);
    let sent = at(10 + IMMEDIATE_COALESCE_SECONDS);
    // Another new item waits for the rate limit, not just the coalescing wait.
    f.db.apply_attention(&[decision("source:a", 0), decision("source:b", 0)], sent)
        .unwrap();
    schedule(&f.db, &f.config, sent).unwrap();
    assert_eq!(
        f.subscription().next_run_at,
        Some(sent + SignedDuration::from_secs(IMMEDIATE_INTERVAL_SECONDS))
    );
}

fn only_new(settings: SubscriptionSettings) -> SubscriptionSettings {
    SubscriptionSettings {
        only_new: true,
        ..settings
    }
}

impl Fixture {
    /// Changes the subscription as the form does: with the baseline of what it now includes.
    fn save(&self, change: impl FnOnce(&mut SubscriptionSettings), now: Timestamp) {
        let sub = self.subscription();
        let mut edited = SubscriptionSettings {
            name: sub.name.clone(),
            destination: sub.destination,
            cadence: sub.cadence,
            time: sub.time.clone(),
            weekday: sub.weekday,
            scope: sub.scope,
            projects: sub.projects.clone(),
            kinds: sub.kinds.clone(),
            reminder_days: sub.reminder_days,
            only_new: sub.only_new,
        };
        change(&mut edited);
        let baseline = baseline_now(&self.db, "ann", &edited, Some(&sub), now).unwrap();
        assert!(
            self.db
                .update_attention_subscription(
                    "ann",
                    &sub.id,
                    sub.version,
                    &edited,
                    (None, None),
                    &baseline,
                    now
                )
                .unwrap()
        );
    }

    /// Creates the fixture's subscription as the form does, after `items` are open.
    fn created_after(settings: &SubscriptionSettings, items: &[AttentionObservation]) -> Self {
        let db = Db::open_in_memory().unwrap();
        db.create_ui_user(&user("ann", false, &["app"])).unwrap();
        db.apply_attention(items, at(10)).unwrap();
        let baseline = baseline_now(&db, "ann", settings, None, at(20)).unwrap();
        let subscription = db
            .create_attention_subscription("ann", settings, (None, None), 20, &baseline, at(20))
            .unwrap()
            .unwrap();
        Self {
            db,
            config: config(50),
            mailer: Recorder::default(),
            subscription,
        }
    }
}

#[test]
fn only_new_digests_list_new_and_changed_items_and_point_to_the_rest() {
    let f = Fixture::with(&only_new(settings(&[AttentionKind::Decision])));
    f.db.apply_attention(&[decision("source:a", 0), decision("source:b", 0)], at(10))
        .unwrap();
    let sent = f.run(at(DAY));
    assert!(
        sent[0]
            .subject
            .starts_with("New: 2 decisions needed · ArtiDezi"),
        "{}",
        sent[0].subject
    );
    // Everything listed is new: no markers, and nothing else is open.
    assert!(sent[0].text.contains("- Review needed: source:a label"));
    assert!(!sent[0].text.contains("[New]") && !sent[0].html.contains(">New</span>"));
    assert!(!sent[0].text.contains("more open"));

    // Only the new item is listed; the rest is counted and left to the Attention page.
    let open = [
        decision("source:a", 0),
        decision("source:b", 0),
        decision("source:c", 0),
    ];
    f.db.apply_attention(&open, at(DAY + 10)).unwrap();
    let sent = f.run(at(2 * DAY));
    assert!(sent[0].subject.starts_with("New: 1 decision needed"));
    assert!(sent[0].text.contains("- Review needed: source:c label"));
    assert!(!sent[0].text.contains("source:a label") && !sent[0].text.contains("source:b label"));
    assert!(
        sent[0]
            .text
            .contains("…and 2 more open on the Attention page.")
    );
    assert!(
        sent[0]
            .html
            .contains("…and 2 more open on the Attention page.")
    );
    let batch = &f.batches()[0];
    assert_eq!((batch.items, batch.new_items), (1, 1));

    // A changed item is listed again.
    let mut changed = decision("source:a", 0);
    changed.reason = "question".into();
    f.db.apply_attention(
        &[changed, open[1].clone(), open[2].clone()],
        at(2 * DAY + 10),
    )
    .unwrap();
    let sent = f.run(at(3 * DAY));
    assert!(sent[0].text.contains("- Answer needed: source:a label"));
    assert!(sent[0].text.contains("…and 2 more open"));

    // Nothing new: nothing is sent, whatever is open.
    assert!(f.run(at(4 * DAY)).is_empty());
    assert_eq!(f.batches()[0].note.as_deref(), Some("Nothing new."));
}

#[test]
fn a_new_subscription_listing_only_new_items_starts_from_what_is_open() {
    let mut waiting = decision("source:later", 0);
    waiting.grace_seconds = 2 * DAY as u32;
    let f = Fixture::created_after(
        &only_new(settings(&[AttentionKind::Decision])),
        &[
            decision("source:a", 0),
            decision("source:b", 0),
            waiting.clone(),
        ],
    );
    // What was open is recorded as sent; an item still in its grace period is not.
    let baseline = f.db.attention_deliveries(&f.subscription).unwrap();
    let mut subjects: Vec<&str> = baseline.iter().map(|d| d.subject.as_str()).collect();
    subjects.sort();
    assert_eq!(subjects, ["source:a", "source:b"]);
    assert!(f.run(at(DAY)).is_empty());

    // The item that was waiting appears and is new; so is one opened later.
    f.db.apply_attention(
        &[
            decision("source:a", 0),
            decision("source:b", 0),
            waiting,
            decision("source:c", 0),
        ],
        at(DAY + 10),
    )
    .unwrap();
    let sent = f.run(at(3 * DAY));
    assert!(sent[0].text.contains("source:later label"));
    assert!(sent[0].text.contains("source:c label"));
    assert!(!sent[0].text.contains("source:a label"));
    assert!(sent[0].text.contains("…and 2 more open"));
}

#[test]
fn turning_only_new_on_keeps_the_backlog_silent_but_not_its_changes() {
    let f = Fixture::new(&[AttentionKind::Decision]);
    f.db.apply_attention(&[decision("source:a", 0), decision("source:b", 0)], at(10))
        .unwrap();
    assert_eq!(f.run(at(DAY)).len(), 1);
    // Since then, a changed, a snoozed and a new item, none of them sent yet.
    let mut changed = decision("source:a", 0);
    changed.reason = "question".into();
    let open = [
        changed,
        decision("source:b", 0),
        decision("source:c", 0),
        decision("source:d", 0),
    ];
    f.db.apply_attention(&open, at(DAY + 10)).unwrap();
    f.db.snooze_attention("ann", "source:d", 1, 1, Some(at(3 * DAY)), at(DAY + 20))
        .unwrap();

    f.save(|s| s.only_new = true, at(DAY + 30));
    // The change of a delivered item still counts; the backlog does not.
    let sent = f.run(at(2 * DAY));
    assert_eq!(sent.len(), 1);
    assert!(sent[0].text.contains("- Answer needed: source:a label"));
    assert!(!sent[0].text.contains("source:c label"));
    assert!(sent[0].text.contains("…and 2 more open"));
    // A snooze that ends brings back nothing: the item was open when the option was turned on.
    f.db.apply_attention(&open, at(3 * DAY + 10)).unwrap();
    assert!(f.run(at(4 * DAY)).is_empty());

    // Turned off again, the digest lists everything open once something is new.
    f.save(|s| s.only_new = false, at(4 * DAY + 10));
    let mut more = open.to_vec();
    more.push(decision("source:e", 0));
    f.db.apply_attention(&more, at(4 * DAY + 20)).unwrap();
    let sent = f.run(at(5 * DAY));
    assert!(
        sent[0]
            .text
            .contains("- [New] Review needed: source:e label")
    );
    assert!(sent[0].text.contains("- Review needed: source:c label"));
}

#[test]
fn widening_an_only_new_subscription_keeps_newly_included_items_silent() {
    let f = Fixture::with(&only_new(SubscriptionSettings {
        scope: SubscriptionScope::Only,
        projects: vec!["app".into()],
        ..settings(&[AttentionKind::Decision])
    }));
    f.set_user(&user("ann", false, &["app", "web"]));
    // A new decision waits for the next digest; a stuck item and another project's decision are
    // not included yet.
    let mut elsewhere = decision("source:web", 0);
    elsewhere.project = Some("web".into());
    let open = [decision("source:a", 0), stuck("source:s"), elsewhere];
    f.db.apply_attention(&open, at(10)).unwrap();

    f.save(
        |s| {
            s.kinds.push(AttentionKind::Stuck);
            s.scope = SubscriptionScope::All;
            s.projects.clear();
        },
        at(20),
    );
    // Only what the subscription now includes for the first time is recorded.
    let recorded: Vec<String> =
        f.db.attention_deliveries(&f.subscription)
            .unwrap()
            .into_iter()
            .map(|d| d.subject)
            .collect();
    assert_eq!(recorded.len(), 2);
    assert!(recorded.contains(&"source:s".to_owned()) && recorded.contains(&"source:web".into()));
    let sent = f.run(at(DAY));
    assert!(sent[0].subject.starts_with("New: 1 decision needed"));
    assert!(sent[0].text.contains("source:a label"));
    assert!(sent[0].text.contains("…and 2 more open"));

    // Narrowing records nothing.
    f.save(|s| s.kinds = vec![AttentionKind::Decision], at(DAY + 10));
    assert_eq!(f.db.attention_deliveries(&f.subscription).unwrap().len(), 3);
}

#[test]
fn only_new_subscriptions_never_remind() {
    let f = Fixture::with(&only_new(reminding(
        settings(&[AttentionKind::Decision]),
        1,
    )));
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    assert_eq!(f.run(at(DAY)).len(), 1);
    // A reminder would be due, but the subscription leaves open items to the Attention page.
    assert!(!reminder_due(&f.subscription(), at(3 * DAY)));
    assert!(f.run(at(3 * DAY)).is_empty());
    assert!(!f.batches()[0].reminder);

    // An immediate one does not queue a reminder either.
    let f = Fixture::with(&only_new(reminding(immediately(), 1)));
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    assert!(f.tick(at(20)).is_empty());
    assert_eq!(f.tick(at(20 + IMMEDIATE_COALESCE_SECONDS)).len(), 1);
    assert!(f.tick(at(3 * DAY)).is_empty());
    assert!(
        f.db.pending_attention_digest_subscriptions()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn only_new_push_messages_count_the_new_items_and_point_to_the_rest() {
    let f = ntfy_fixture(&only_new(pushed(&[AttentionKind::Decision])), 10);
    f.db.apply_attention(&[decision("source:a", 0), decision("source:b", 0)], at(10))
        .unwrap();
    f.enqueue(at(DAY));
    deliver(&f.db, &f.config, &f.mailer, at(DAY)).unwrap();
    f.db.apply_attention(
        &[
            decision("source:a", 0),
            decision("source:b", 0),
            decision("source:c", 0),
        ],
        at(DAY + 10),
    )
    .unwrap();
    f.mailer.take_ntfy();
    f.enqueue(at(2 * DAY));
    deliver(&f.db, &f.config, &f.mailer, at(2 * DAY)).unwrap();
    let push = &f.mailer.take_ntfy()[0];
    assert_eq!(
        push.title,
        format!(
            "New: 1 needs attention · ArtiDezi {}",
            f.config.instance.name
        )
    );
    assert!(push.message.starts_with("1 decision needed · Phone\n"));
    assert!(push.message.contains("• Review needed: source:c label"));
    assert!(!push.message.contains("[New]") && !push.message.contains("source:a label"));
    assert!(
        push.message
            .ends_with("\n…and 2 more open on the Attention page."),
        "{}",
        push.message
    );
}

#[test]
fn a_test_digest_shows_the_next_digest_and_changes_nothing() {
    let f = Fixture::with(&only_new(settings(&[AttentionKind::Decision])));
    // Nothing open: the test says so.
    let test = test_digest(&f.db, &f.config, "ann", &f.subscription, at(10))
        .unwrap()
        .unwrap();
    assert_eq!(test.destination, "ann@example.com");
    let DigestMessage::Email(email) = &test.message else {
        panic!("expected an email");
    };
    assert!(
        email.subject.starts_with("[Test] nothing open · ArtiDezi"),
        "{}",
        email.subject
    );
    assert!(
        email
            .text
            .contains("Nothing is open in this subscription’s scope now")
    );

    f.db.apply_attention(&[decision("source:a", 0), decision("source:b", 0)], at(10))
        .unwrap();
    assert_eq!(f.run(at(DAY)).len(), 1);
    let state = |f: &Fixture| {
        let sub = f.subscription();
        (
            f.db.attention_deliveries(&f.subscription).unwrap().len(),
            f.batches().len(),
            sub.last_sent_at,
            sub.last_error_at,
            sub.next_run_at,
            sub.version,
        )
    };
    let before = state(&f);

    // Nothing new: the test lists what is open, unmarked.
    let test = test_digest(&f.db, &f.config, "ann", &f.subscription, at(DAY + 10))
        .unwrap()
        .unwrap();
    let DigestMessage::Email(email) = &test.message else {
        panic!("expected an email");
    };
    assert!(
        email.subject.starts_with("[Test] 2 decisions needed"),
        "{}",
        email.subject
    );
    assert!(
        email
            .text
            .contains("Nothing is new, so no digest would be sent now")
    );
    assert!(email.text.contains("- Review needed: source:a label"));
    assert!(email.html.contains("Test message."));

    // Something new: exactly what the next digest would list.
    f.db.apply_attention(
        &[
            decision("source:a", 0),
            decision("source:b", 0),
            decision("source:c", 0),
        ],
        at(DAY + 20),
    )
    .unwrap();
    let test = test_digest(&f.db, &f.config, "ann", &f.subscription, at(DAY + 30))
        .unwrap()
        .unwrap();
    let DigestMessage::Email(email) = &test.message else {
        panic!("expected an email");
    };
    assert!(email.subject.starts_with("[Test] New: 1 decision needed"));
    assert!(email.text.contains("source:c label") && !email.text.contains("source:a label"));
    assert!(email.text.contains("…and 2 more open"));
    assert_eq!(state(&f), before, "a test changes nothing");
    // The real digest still lists the new item.
    assert!(f.run(at(2 * DAY))[0].text.contains("source:c label"));

    // Someone else's subscription, or an unusable destination, cannot be tested.
    assert!(matches!(
        test_digest(&f.db, &f.config, "root", &f.subscription, at(DAY)).unwrap(),
        Err(TestRefused::NotFound)
    ));
    let mut config = f.config.clone();
    config.instance.notifications.as_mut().unwrap().email = None;
    assert!(matches!(
        test_digest(&f.db, &config, "ann", &f.subscription, at(DAY)).unwrap(),
        Err(TestRefused::Unavailable(Unavailable::EmailOff))
    ));
}

#[test]
fn a_test_push_is_marked_as_a_test() {
    let f = ntfy_fixture(&pushed(&[AttentionKind::Decision]), 10);
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    let test = test_digest(&f.db, &f.config, "ann", &f.subscription, at(20))
        .unwrap()
        .unwrap();
    assert_eq!(test.destination, "ntfy:artidezi-ann");
    let DigestMessage::Ntfy(push) = &test.message else {
        panic!("expected a push");
    };
    assert!(
        push.title.starts_with("[Test] 1 needs attention"),
        "{}",
        push.title
    );
    assert!(
        push.message
            .starts_with("Test message: what the next digest would list now."),
        "{}",
        push.message
    );
    assert!(
        f.db.attention_deliveries(&f.subscription)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_test_is_sent_only_while_the_account_and_subscription_are_unchanged() {
    let f = Fixture::new(&[AttentionKind::Decision]);
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    let test = test_digest(&f.db, &f.config, "ann", &f.subscription, at(20))
        .unwrap()
        .unwrap();
    assert!(test_still_current(&f.db, "ann", &f.subscription, &test).unwrap());
    // A grant revoked while the test was prepared: it must be built again, without the item.
    f.set_user(&user("ann", false, &[]));
    assert!(!test_still_current(&f.db, "ann", &f.subscription, &test).unwrap());
    let rebuilt = test_digest(&f.db, &f.config, "ann", &f.subscription, at(30))
        .unwrap()
        .unwrap();
    let DigestMessage::Email(email) = &rebuilt.message else {
        panic!("expected an email");
    };
    assert!(!email.text.contains("source:a label"), "{}", email.text);
    assert!(test_still_current(&f.db, "ann", &f.subscription, &rebuilt).unwrap());
    // So must a changed subscription, and a disabled account cannot send one.
    f.edit(|s| s.name = "Renamed".into(), at(40));
    assert!(!test_still_current(&f.db, "ann", &f.subscription, &rebuilt).unwrap());
    f.set_user(&UiUser {
        disabled: true,
        ..user("ann", false, &["app"])
    });
    assert!(matches!(
        test_digest(&f.db, &f.config, "ann", &f.subscription, at(50)).unwrap(),
        Err(TestRefused::AccountDisabled)
    ));
}

#[test]
fn a_test_says_when_a_reminder_is_due() {
    let f = Fixture::with(&reminding(settings(&[AttentionKind::Decision]), 1));
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    assert_eq!(f.run(at(DAY)).len(), 1);
    let note = |now| {
        let test = test_digest(&f.db, &f.config, "ann", &f.subscription, now)
            .unwrap()
            .unwrap();
        let DigestMessage::Email(email) = test.message else {
            panic!("expected an email");
        };
        email
    };
    let email = note(at(DAY + 10));
    assert!(
        email
            .text
            .contains("Nothing is new, so no digest would be sent now")
    );
    let email = note(at(2 * DAY));
    assert!(
        email
            .subject
            .starts_with("[Test] Reminder: 1 decision needed"),
        "{}",
        email.subject
    );
    assert!(email.text.contains("but a reminder is due"));
    assert!(email.text.contains("- Review needed: source:a label"));
}

#[test]
fn a_test_whose_access_is_revoked_just_before_sending_is_not_sent() {
    let f = Fixture::new(&[AttentionKind::Decision]);
    f.db.apply_attention(&[decision("source:a", 0)], at(10))
        .unwrap();
    let test = test_digest(&f.db, &f.config, "ann", &f.subscription, at(20))
        .unwrap()
        .unwrap();
    assert!(test_still_current(&f.db, "ann", &f.subscription, &test).unwrap());
    // Built and checked; the grant is revoked while the send waits.
    let sent = send_test_with(&f.db, "ann", &f.subscription, &test, &f.mailer, &mut || {
        f.set_user(&user("ann", false, &[]))
    })
    .unwrap();
    assert!(sent.is_none(), "stale tests are not sent");
    assert!(f.mailer.take().is_empty());
    // Built again, it no longer lists the item.
    let rebuilt = test_digest(&f.db, &f.config, "ann", &f.subscription, at(30))
        .unwrap()
        .unwrap();
    assert!(
        send_test(&f.db, "ann", &f.subscription, &rebuilt, &f.mailer)
            .unwrap()
            .unwrap()
            .is_ok()
    );
    let sent = f.mailer.take();
    assert!(!sent[0].text.contains("source:a label"), "{}", sent[0].text);
    // A subscription deleted while the send waits sends nothing either.
    let sub = f.subscription();
    let sent = send_test_with(
        &f.db,
        "ann",
        &f.subscription,
        &rebuilt,
        &f.mailer,
        &mut || {
            assert!(
                f.db.delete_attention_subscription("ann", &sub.id, sub.version)
                    .unwrap()
            );
        },
    )
    .unwrap();
    assert!(sent.is_none() && f.mailer.take().is_empty());
}
