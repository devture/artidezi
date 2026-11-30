<!--
SPDX-FileCopyrightText: 2026 Slavi Pantaleev

SPDX-License-Identifier: Apache-2.0
-->

# Attention and notifications — proposal

Status: design proposal, not implemented. ArtiDezi has no outbound messaging today, accounts have no
delivery addresses, issues are not observed, and `/` redirects to the task list.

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
maintenance does not mute attention. Today [`tick_at`](../../crates/orchestrator/src/maintenance.rs)
returns early while paused, so this needs a separate step.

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

A user can have several subscriptions. Each has:

- a name and a destination;
- a schedule: daily or weekly at a time in the user's time zone, or immediate (coalesced over a few
  minutes and rate-limited);
- a scope: all readable projects, a list, or all except a list;
- kinds, and an optional minimum item age;
- an optional reminder interval for items that stay open;
- later, an optional prompt for commentary.

The default is one daily digest; immediate subscriptions are opt-in. For example, a user may
receive decisions needed daily for most projects and everything else weekly, and exclude a project
they no longer care about. Reducing update volume at the source remains the updater's job, for
example its schedule.

A user can **mute** a single item from the Attention page, keyed by user, subject and episode: until
it changes (a new semantic revision or a new episode ends the mute) or for a number of days (expiry
makes it eligible again without a forge event). Muted items stay visible on the page. Subscriptions
do not filter on titles or dependency names: those come from untrusted forge text.

Defined behavior for daylight-saving changes and downtime: a missed run sends one late message, not
several. No general cron expressions or heartbeat messages.

### Storage and authority

Subscriptions, schedules, mutes and prompts are personal preferences: stored in SQLite, edited on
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
  checked again too: resolved or muted items are dropped, and a batch left with nothing to say is
  cancelled.
- An item counts as delivered only after the channel accepts the batch. A message has a cap; items
  beyond it ("N more") are not marked delivered, and the next run shows never-shown items first.
- A crash after the mail server accepts a message can cause a duplicate.
- Delivery failures show on the Account and Attention pages, not through the failing channel.

A controller that is down cannot report itself. Monitor it externally.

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

`/` becomes **Attention**: the user's items, filtered by grants, with ages, links and mutes; delivery
status of the user's subscriptions; and a short system summary (tasks in flight, holds by reason,
oldest hold) linking to the existing Workers page.

## Phases

1. Items of the first kinds and the Attention page. Everyone can see what would be sent.
2. Subscriptions: daily email digests with the factual renderer and per-item mutes. Then weekly and
   immediate schedules, reminders and ntfy, one at a time.
3. Observation-only human activity and updater health, with the coverage preview. After that, users
   can stop watching repositories one at a time.
4. Optional model commentary; later, read-only query tools scoped to the user's grants and a
   two-way chat integration.
