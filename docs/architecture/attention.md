<!--
SPDX-FileCopyrightText: 2026 Slavi Pantaleev

SPDX-License-Identifier: Apache-2.0
-->

# Attention and notifications

Status: phase 1 is implemented: attention items of the first kinds, per-user snoozes and the
Attention page ([user guide](../user-guide/attention.md)). Email digests from phase 2 are
implemented too: self-service subscriptions with daily, weekly and immediate schedules and optional
reminders ([user guide](../user-guide/attention.md#email-digests),
[operator setup](../user-guide/operations.md#email-digests)). Everything else on this page remains a
proposal: ntfy, a minimum item age, model commentary, coverage and observing issues.

## Goal

Forge notifications scale with automation, not with the need for people. Each routine update can
send its watchers an email when the PR opens, when its assessment is published and when it merges,
with nothing for anyone to do. Across many repositories this hides the few changes that do need a
person.

The intended result:

- On the happy path nobody is notified.
- A problem that recovers by itself within a grace period notifies nobody.
- A problem that needs a person is reported later, in a digest across the user's projects, on a
  schedule the user chooses. Each subscription run sends one message covering the instance's
  projects; separate ArtiDezi instances are not aggregated.
- People can then stop watching repositories where automation opens most PRs, because ArtiDezi
  shows them what watching would have shown and still matters.

ArtiDezi does not mention people or request reviews on the forge to get attention: that is another
notification path and reaches every watcher. Subscriptions are the only path. Personal forge watch
settings remain each person's choice; ArtiDezi only shows whether its coverage makes unwatching safe.

## Two layers

1. **Attention items**: deterministic code derives what needs a person from ArtiDezi's state and
   forge observation, and shows it on an **Attention** page.
2. **Subscriptions**: each user chooses which items reach them, through which destination and when.

No model decides whether a mandatory item exists or is shown. An optional model may add commentary
later, under the limits below.

## Attention items

Items are a derived projection, not another task state machine. Maintenance recomputes them from
existing evidence (`tasks`, `pr_sources`, `task_holds`, `merge_requests`, `events`, workers) and new
observation records.

Raw task state does not express whether a person is needed. `needs_human` can recover by itself:
[failed-checks holds](../../crates/orchestrator/src/source_ci.rs) schedule their own recheck.
`awaiting_review` also covers adaptations waiting for automatic merge. A comment-only assessment can
be `done` while its source PR still waits for a person to merge it. Classification therefore uses
source ownership, the hold's reason, releases and schedule, publication policy and proposal state.
An operator's pause is deliberate silence.

Each item has:

- a **subject**: a source PR, an issue, a task, a worker or a scan target;
- an **episode**: one continuous unresolved period. Retries, rebases and new tasks for the same
  subject continue the episode, so grace periods do not restart and nothing is reported twice;
- kind and severity (`action`: a person must act; `info`);
- `opened_at` and `eligible_at` (opened plus the kind's grace period). Reaching `eligible_at` makes
  an item deliverable without any other event;
- a semantic revision, changed only by meaningful changes, not by age or counts;
- `resolved_at`, set only by a successful observation. A failed scan keeps the last evidence;
- a link built by the controller, and display fields marked trusted (identifiers, states, ages) or
  untrusted (forge titles and bodies, agent text).

Grace periods have per-kind instance defaults with project overrides. Automatic waits get longer
defaults. Observation and projection keep running while automatic work is paused: pausing
maintenance does not silence attention.

### Implementation

[`project_attention_at`](../../crates/orchestrator/src/attention.rs) runs on every maintenance tick,
before [`tick_at`](../../crates/orchestrator/src/maintenance.rs) returns early for a paused instance.
It reads only SQLite and the configuration: tracked sources with their holds and reevaluations,
tasks, task holds, merge-request states, merge events of done source tasks, queued attempts and
workers. It makes no forge request. Subjects are `source:<tracking id>` for an incoming change,
`task:<id>` for a manual task and `pool:<name>` for a worker pool; a superseded source task is not a
subject of its own, so its source's item continues.

[`apply_attention`](../../crates/store/src/db/attention.rs) replaces the open items in one
transaction ([`attention_items`](../../crates/store/src/migrations/0017_attention.sql)). A subject
observed again keeps its episode, opening time and episode number; one no longer observed is
resolved; one observed later opens the next episode. Episode numbers come from a per-subject counter
([`attention_subjects`](../../crates/store/src/migrations/0018_attention_episodes.sql)) that
outlives forgotten items, so a number is never reused. A pass writes only items whose stored fields
changed. A new episode opens when its evidence says the problem began (the hold's `since`, the
task's last state change or the oldest waiting attempt), never in the future, so existing problems
are not delayed by an upgrade. `eligible_at` is recomputed from the current grace period on every
pass. The semantic revision is the pair of kind and reason: it does not change with titles, heads,
counts or ages. A kind change keeps the episode, so a stuck retry that runs out continues as a
decision with the decision grace counted from the original opening. Resolved episodes are kept for
30 days. A database error leaves the previous items unchanged and is reported with the tick's other
errors.

Classification of a source follows this order: an operator's pause, or a confirmed closed source,
gives no item; a hold decides next (question, budget, stopped delivery, intake and unclassified holds
need a decision; delivery retries, failed runs and blockers with a scheduled retry, and failed checks
that green checks or a new head release, are stuck; the same failures without an automatic release
need a decision); then a recorded target conflict is stuck; then the latest task's state:
`needs_human` without a hold is a decision, CI waits and waiting retries are stuck, `awaiting_review`
is a decision unless its adaptations still merge automatically (the frozen `adaptation_action` is
`merge`, the current configuration still authorizes it, no `publication.workflow_authorized` event
required a person, no adaptation was closed, and no open adaptation's merge was refused or ran out
of tries at its recorded head, all from stored events), a running retry (counted `failed`,
`target_change`, `retry_later` or `retry_later_slow` reevaluations) continues as stuck, and a `done`
task whose source is still open needs a merge unless ArtiDezi merged the source
(`source.merge_accepted`/`source.merge_observed`) or one of its adaptations. A dry-run (`shadow`)
task gives no review or merge item, since ArtiDezi published nothing; its holds and `needs_human`
state still count. Manual tasks use their
`task_holds` entry the same way, and `merge_request_with_automerge` delivery makes review a wait.
Decisions and system items have severity `action`; stuck items are `info`, since automation still
owns them.

A pool item opens when a due attempt in the pool has no available worker that can take it: seen
within five minutes, not quarantined, drained or cooling down, and last offering harnesses, versions
and tags that meet the attempt's job under the leasing rules. Work that only drained workers could
take is a deliberate stop with no item. Durable forge and discovery
failure outcomes are not recorded yet, so persisting failures are not yet System items.

### Kinds

First, from existing state:

- **Decision needed**: a hold only a person can release, an exhausted run budget, an unclassified
  hold, an adaptation waiting for human review, or a finished assessment whose source PR waits for a
  human merge.
- **Stuck**: automatic retries, waits or target conflicts that have not recovered within their grace
  period.
- **System**, offered only to instance administrators: workers lost while work waits (allowing for
  drain and redundancy), and forge or discovery failures that persist. Such failures are mostly
  logged today, so this needs durable observation outcomes and last-success times.

Later, from new observation-only forge reads that do not depend on assessment handlers:

- **Human activity** in watched repositories: new, reopened or ready-for-review PRs and issues, human
  comments or change requests on bot PRs, PRs from bots that no handler covers, and threads with no
  reply from anyone other than the author and bots for a configured time.
  [Discovery](../../crates/orchestrator/src/discovery.rs) today skips untracked PRs without an
  assessment handler, ignored PRs and other target branches.
- **Updater health**: failing updater runs, an expected run that is overdue, configuration problems
  reported by the updater, and failing default-branch checks.

When a repository is enrolled, past activity is baselined so nothing floods in. Anything unresolved
at that moment becomes an item whose grace period starts at enrollment, and is shown as backlog
before coverage counts as complete.

## Forge load

Attention must not multiply forge requests.

- The Attention page, subscriptions, coverage and delivery read only ArtiDezi's database. Nothing
  makes a forge request per user, subscription or message.
- Authorization uses ArtiDezi's project grants only, never forge-side permissions.
- New observation shares discovery's scan of each repository: a cached inventory updated by
  paginated incremental listings where the endpoint supports them, including closures and reopenings.
  Watermarks advance only after a complete successful pass, and a periodic full reconciliation
  catches what incremental listings miss. Conditional requests are used where supported. Providers
  and endpoints differ; each adapter declares what it supports.
- Listings do not reliably reflect CI status or reviews. These get bounded, signal-specific refreshes
  for every open subject in a watched repository: often for subjects with an unresolved item, slowly
  and staggered for the rest. Full reconciliation includes them. Cost grows with open PRs, not users.
- Updater health is checked at a slow cadence.

Forge webhooks could later replace part of the polling.

## Subscriptions

Implemented so far: digests by email, with a name, a daily, weekly or immediate schedule, a scope,
kinds and an optional reminder interval; see [Digest implementation](#digest-implementation). The
rest of this section is the full proposal.

A user can have several subscriptions. Each has:

- a name and a destination;
- a schedule: daily or weekly at a time in the user's time zone, or immediate (coalesced over a few
  minutes and rate-limited);
- a scope: all readable projects, a list, or all except a list;
- kinds, and an optional minimum item age;
- an optional reminder interval for items that stay open;
- later, an optional prompt for commentary.

The proposal's default is one daily digest; the implementation creates none and suggests "Daily"
instead, since an address alone does not say the user wants mail. Immediate subscriptions are
opt-in. For example, a user may
receive decisions needed daily for most projects and everything else weekly, and exclude a project
they no longer care about. Reducing update volume at the source remains the updater's job, for
example its schedule.

A user can **snooze** a single item from the Attention page (implemented), keyed by user, subject and
episode ([`attention_snoozes`](../../crates/store/src/migrations/0017_attention.sql)): for 1, 7 or 30
days, or until it changes. Every snooze records the revision it was given for and also ends early
when that revision changes or a new episode starts; an expired snooze makes the item visible again
without a forge event. Snoozed items stay listed on the page's Snoozed tab, and digests skip
them. Subscriptions
do not filter on titles or dependency names: those come from untrusted forge text.

Defined behavior for daylight-saving changes and downtime: a missed run sends one late message, not
several. No general cron expressions or heartbeat messages.

### Storage and authority

Subscriptions, schedules, snoozes and prompts are personal preferences: stored in SQLite, edited on
the Account page and kept across [account reconciliation](web-access.md). Identity, grants and
destinations remain configuration. Email addresses and [ntfy](https://ntfy.sh/) topics are set by
the operator: a self-chosen topic may be publicly readable or belong to someone else. Topics must be
access-controlled on an operator-configured server, and arbitrary endpoint URLs are not accepted.
Server credentials are instance configuration.

A subscription's scope is intersected with the user's current grants when a message is built and
again before every send or retry. If access changed, the message is rebuilt. Counts, overflow
summaries and links are filtered the same way. Disabled accounts receive nothing.

### Coverage

Coverage is computed per repository and kind from enabled users with current grants, matching
subscriptions and usable destinations. Administrators see gaps, such as a project whose
subscriptions only cover updater health. A per-user preview for each repository shows the observed
kinds, unsupported signals, observation freshness and the matching subscription and destination. A
missing updater expectation or unreadable run data shows as uncovered. Intentional exclusions stay
explicit.

## Delivery

Messages are durable batches (pending, sent, failed) with bounded retries and history. Sending runs
outside the serialized controller operation and continues while automatic work is paused.

- Subscriptions and destinations are versioned. Before every attempt, a batch whose subscription,
  scope or destination changed, or was disabled, is cancelled or rebuilt. Item eligibility is
  checked again too: resolved or snoozed items are dropped, and a batch left with nothing to say is
  cancelled.
- An item counts as delivered only after the channel accepts the batch. A message has a cap; items
  beyond it ("N more") are not marked delivered, and the next run shows never-shown items first.
- An immediate subscription's rate limit covers every attempt: its retries wait at least as long.
- A crash after the mail server accepts a message can cause a duplicate.
- Delivery failures show on the Account and Attention pages, not through the failing channel.

A controller that is down cannot report itself. Monitor it externally.

### Digest implementation

Subscriptions ([`attention_subscriptions`](../../crates/store/src/migrations/0019_attention_digests.sql))
belong to an account ID and survive account reconciliation; every change increments their
`version`, and forms carry it, so a stale form or a change from another window is refused. The
address is the account's `email` in `ui_access`, read from configuration at each attempt.

[`digests::schedule`](../../crates/orchestrator/src/digests.rs) stores each daily or weekly
subscription's next run with the time zone it was computed in; weekly ones also store an ISO
`weekday` ([migration](../../crates/store/src/migrations/0020_digest_schedules.sql)). A run that came
due queues one batch (`attention_digests`, at most one pending per subscription) and moves the next
run to the first occurrence after now, so downtime yields one late batch. A change of the user's
time zone reschedules without sending. Times skipped by daylight saving run after the gap; repeated
times run at their first occurrence.

An immediate subscription has no scheduled run. Each pass, unless a batch is pending, the scheduler
selects its items as a digest would, from the database only. When something is new and no run is
set, it stores a run five minutes ahead, but no earlier than 30 minutes after the later of the last
accepted digest and the last failure; items arriving before then are listed in the same batch. A
stored run survives a restart. When the run comes due, one batch is queued and the run cleared; if
nothing is new by then, the run is cleared without a batch.

`reminder_days` sets an optional reminder, counted from `last_sent_at`, the last accepted digest of
the subscription. A batch built with nothing new is sent as a reminder instead of being cancelled
when the reminder is due at the attempt (not the missed run time, so a run caught up after downtime
still reminds) and the selection lists at least one item. Daily and weekly
runs allow 12 hours of slack, so a digest sent late does not push a daily reminder to the next
day. Immediate subscriptions queue a reminder batch when it is due, something is open and the rate
limit allows it, and check again on later passes otherwise, so an expired snooze is picked up
without a batch per pass. Reminders list everything open without New markers, prefix the subject
with "Reminder:" and are recorded on the batch (`reminder`). Any accepted digest restarts the
count.

[`digests::deliver`](../../crates/orchestrator/src/digests.rs) attempts due batches. Each attempt
rebuilds the message from one read transaction: it cancels the batch if the subscription was
deleted or paused, the account disabled, email unconfigured or the address removed. Before the
message goes to the mail server, a conditional update releases the batch only if it is still
pending, its subscription still exists, is enabled and has the version the message was built from,
and the account is still enabled at the same revision; it records that version and the address on
the batch. If anything changed in the meantime, the attempt is built again, so a deletion, pause or
edit during preparation is never missed. The items are those eligible and unresolved, visible to the account's current
grants (System and instance items for administrators only), in the subscription's kinds and scope,
and not snoozed by the user. An item is new when `attention_deliveries` has no row for its subject
and episode in this subscription, or one with an older revision. No new item cancels the batch as
"Nothing new." Episodes never delivered sort first, then revised items, then unchanged ones, each by
age, so a daily revised item cannot crowd out a never-delivered one; the per-message cap cuts the
rest, which are not recorded as delivered. Only after the SMTP server accepts the message does one transaction mark the
batch sent and record the listed items' revisions. Delivery rows of items forgotten after 30 days
are removed.

The server runs scheduling and delivery every 30 seconds on the blocking pool with the
[state handle](../../crates/orchestrator/src/state.rs): never inside the serialized controller
operation, and each database call holds the connection lock only for its own queries, so the SMTP
exchange holds no lock. It does not consult the automatic-work pause and makes no forge request.
SMTP uses lettre with rustls and the platform verifier; messages carry `Auto-Submitted:
auto-generated` and a per-instance `List-Id`, and headers are built only from trusted text.

## Message content

Every `action` item in a message is rendered by the controller, grouped by project, one line each:
project, kind, age and link. Untrusted text is quoted, length-capped and escaped: control characters,
HTML, embedded links and images, and anything that could inject mail headers.

Optional model commentary per subscription comes last. The current worker harnesses run with tools
and credentials, so it needs a separate generation path with tools disabled by construction and
bounded input, output, cost and time. Its input is a frozen snapshot of the selected items and the
user's prompt. Its output is text plus item keys; unknown keys are rejected. It can prioritize and
summarize, but it never removes or replaces the factual list, and the prompt affects presentation
only. A worker pool that runs it must be allowed to see every included project. If it fails, the
factual list is sent alone. It may skip a message only when the message has no `action` items.

## Attention page

Implemented: `/` redirects to **Attention**, the first navigation entry. Its badge counts eligible,
unsnoozed items the user can see. The page shows a summary strip (tasks working, waiting for CI and
waiting to retry, the oldest automatic wait, and workers online linking to the Workers page), tabs for
Needs a decision, Stuck, System (administrators only) and Snoozed, and items grouped by project with a
controller-built link, a status pill, the escaped untrusted title, the age and a snooze control. The
snooze control works without JavaScript. Grants are applied when the page and badge are built and
again when a snooze is posted; posting requires the session's CSRF token and read access. A short
note shows when the user's digests were last sent and run next, or that the last one failed.

## Phases

1. Items of the first kinds and the Attention page. Everyone can see what would be sent.
   **Implemented**, except durable forge and discovery failure outcomes for System items.
2. Subscriptions: email digests with the factual renderer and per-item snoozes, on daily, weekly or
   immediate schedules with optional reminders (**implemented**). Then ntfy (proposed).
3. Observation-only human activity and updater health, with the coverage preview. After that, users
   can stop watching repositories one at a time.
4. Optional model commentary; later, read-only query tools scoped to the user's grants and a
   two-way chat integration.
