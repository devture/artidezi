<!--
SPDX-FileCopyrightText: 2026 Slavi Pantaleev

SPDX-License-Identifier: Apache-2.0
-->

# Attention and notifications

Status: phase 1 is implemented: attention items of the first kinds, per-user snoozes and the
Attention page ([user guide](../user-guide/attention.md)). Digests from phase 2 are
implemented too: self-service subscriptions with daily, weekly and immediate schedules and optional
reminders, sent by email or [ntfy](#ntfy) ([user guide](../user-guide/attention.md#digests),
operator setup for [email](../user-guide/operations.md#email-digests) and
[ntfy](../user-guide/operations.md#ntfy-digests)). From phase 3,
[observation](#observation) of people's activity and Renovate health is implemented, and so is the
per-user [coverage preview](#coverage) ([user guide](../user-guide/attention.md#what-can-i-stop-watching)).
Everything else on this page remains a proposal: coverage gaps for administrators, a minimum item
age and model commentary.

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
workers, and the [observation](#observation) inventory. It makes no forge request. Subjects are
`source:<tracking id>` for an incoming change, `task:<id>` for a manual or fix task, `pool:<name>`
for a worker pool, `improvement:<finding id>` for an [improvement issue](improvements.md),
`findings:<attempt id>` for a findings document dropped as a whole, and `people:…` and
`renovate:…` for observed subjects; a superseded source task is not a subject of its own, so its
source's item continues.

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
Fix tasks are classified like manual tasks, with their decisions named for fixes: review is **Fix
ready for review**, and any other decision, or a problem only the fix's events show (a conflict it
gave up revising), is **Fix needs attention**. Improvement rows add **Report only** for an open
issue in a repository ArtiDezi does not change, and **Fix needs attention** for a declined fix, a
fix task closed without a PR, a failed issue close or a fix PR left open after its issue ended.
Rows whose issue was never opened (refused, failed or conflicting writes) and rejected or missing
findings leave nothing to act on, so their items resolve after 14 days, well after a digest
reported them. All of them are decisions; [`improvement_view.rs`](../../crates/orchestrator/src/improvement_view.rs)
derives them from the same standing as the Improvements page.
Decisions and system items have severity `action`; stuck items are `info`, since automation still
owns them.

A pool item opens when a due attempt in the pool has no available worker that can take it: seen
within five minutes, not quarantined, drained, cooling down or waiting for disk space, and last offering harnesses, versions
and tags that meet the attempt's job under the leasing rules. Work that only drained workers could
take is a deliberate stop with no item. Durable forge and discovery
failure outcomes are not recorded yet, so persisting failures are not yet System items.

### Kinds

First, from existing state:

- **Decision needed**: a hold only a person can release, an exhausted run budget, an unclassified
  hold, an adaptation waiting for human review, or a finished assessment whose source PR waits for a
  human merge.
- **Stuck**: automatic retries, waits or target conflicts that have not recovered within their grace
  period, and Renovate problems from [observation](#renovate-health). The page's "oldest automatic
  wait" leaves Renovate out.
- **System**, offered only to instance administrators: workers lost while work waits (allowing for
  drain and redundancy), and forge or discovery failures that persist. Such failures are mostly
  logged today, so this needs durable observation outcomes and last-success times.

From observation-only forge reads that do not depend on assessment handlers
([implemented](#observation)):

- **From people** in watched repositories: new, reopened or ready-for-review PRs and issues, human
  comments or change requests on bot PRs, PRs from bots that no handler covers, and threads with no
  reply from anyone other than the author and bots for a configured time.
  [Discovery](../../crates/orchestrator/src/discovery.rs) skips untracked PRs without an
  assessment handler, ignored PRs and other target branches; observation does not.
- **Updater health**, listed as Stuck: Renovate reports a configuration error, or Renovate shows no
  activity for a configured time. Failing updater runs and failing default-branch checks remain
  proposals.

When a repository is enrolled, past activity is baselined so nothing floods in. Anything unresolved
at that moment becomes an item whose grace period starts at enrollment, and is shown as backlog
before coverage counts as complete.

## Observation

[`observation.rs`](../../crates/orchestrator/src/observation.rs) reads the repositories listed in
the `pull_requests.repositories` of every project whose `attention.observe` keeps `people` or
`renovate` on (both are by default). A repository is keyed by forge and lowercased remote and read
once however many projects watch it; each watching project gets its own items. A repository no
project watches any more is forgotten with its inventory, so watching it again enrolls it afresh.

Maintenance calls it on every tick before the pause check, like the projection: pausing automatic
work does not stop observation. Each repository has its own persisted `next_at`; a new one is first
read at a spread offset, and at most four repositories are read per tick. A pass reads, in order:

1. **Issues and pull requests**: every open one on enrollment and on each complete listing (daily
   by default), otherwise everything updated since the watermark, in every state. The watermark is
   the newest update time an enrollment or incremental listing reported, so clocks need not agree.
   Closing and reopening move the update time, so incremental listings see them. A complete listing
   does not move the watermark: it reports only open threads, so a thread closed before the newest
   update it reported would otherwise never be listed closed. An open thread missing from two
   complete listings in a row counts as closed. An incremental listing with more entries than one
   listing reports, such as after an outage of some hours, would be refused on every pass: the
   pass lists every open thread instead and moves the watermark to the newest update it reported
   or to ten minutes before the pass, whichever is later. The next pass lists every open thread
   again, so a thread closed meanwhile counts as closed then. The `threads` signal's detail and
   the logs say so. A complete listing that is itself too large is retried after the complete-listing
   interval rather than every pass.
2. **Conversation comments** of the repository since their own watermark. On enrollment it starts
   ten minutes before enrollment; earlier replies come from the backfill. A comment on a thread no
   listing has reported yet, such as one opened after this pass's issue listing, is not kept, but
   its thread number is (`unlisted_comments`, for two complete-listing intervals): once listed,
   that thread's whole conversation is read before it gives an item. A listing with more
   comments than one listing reports would be refused on every pass: instead, it continues from
   ten minutes before the pass, and every open thread updated since the old watermark (a comment
   moves its thread's update time) has its conversation read again by the backfill
   (`history_due`). What was read before stays evidence until then, so items stay as they were
   rather than becoming backlog, and nothing is skipped. The `comments` signal's detail and the
   logs say so; the signal is `catching_up` until the threads are read.
3. **Backfill**: every comment of up to ten threads per pass that were open at enrollment and had
   comments, including bots' pull requests and ArtiDezi's improvement issues but not other bots'
   issues, of threads with unlisted
   comments, which come first, and of threads read again after a comment listing too large,
   which come after every thread whose history is unknown. The read replaces the thread's
   comments, so a deleted one goes. Forges list no deletions: a listing that reports a thread with
   fewer comments than before marks its conversation for reading again (`history_due`), with the
   threads read again after a comment listing too large. Forgejo does not move a thread's update
   time on a deletion, so there the daily complete listing, or the thread's next update, notices
   it. A deletion and a new comment between two listings of a thread cancel out and go unnoticed. Until a thread's history (and,
   for a pull request open at enrollment, its reviews) is read, it gives no item, and the
   `comments` signal is `catching_up`.
4. **Reviews** of up to 20 open, non-draft pull requests whose update time changed since their
   reviews were last read, newest first. A review listing reports every review, so it replaces
   the pull request's reviews: one dismissed or deleted since no longer counts. A complete listing
   marks them all for reading again, after the changed ones; what was read before stays evidence
   until then, so their items stay.
   While reads remain, the `reviews` signal is `catching_up`.
5. **Target branches** of up to five open bot pull requests per pass whose update time changed
   since their target was last read, since an update may have retargeted them. Discovery shares
   its complete open pull request listing, which counts as such a read; while automatic work is
   paused discovery stops, and observation reads them itself: the pull request alone
   (`pull_request_target`), without the checks and details a full read includes. Until read, a
   target counts as the configured branch, so the `targets` signal is `catching_up` while any open
   bot pull request's target is unread.
6. **Renovate health**, derived from the stored threads without a request, every six hours by
   default, on complete listings and when a Renovate issue changed.

Steps 2 to 5 serve only classification of people's activity: when no project watching the
repository keeps `people` on, they are skipped, the `comments`, `reviews` and `targets` signals are
`not_observed`, and the repository's people enrollment (`people_enrolled_at`) is cleared. When a project observes people
there again, people's activity is enrolled afresh, as on enrollment: the comment watermark starts
ten minutes before then, since the comments made meanwhile may be more than one listing reports,
every stored thread becomes baseline, and open threads with comments have their history and
reviews read again by the backfill and review steps. What is unresolved then is backlog from the
new enrollment, and people's items wait for it like on a new repository. The `comments`,
`reviews` and `targets` signals' enrollment restarts then too.

The inventory ([migration](../../crates/store/src/migrations/0021_attention_observation.sql)) keeps
each repository's schedule, watermarks, last listing time, enrollment time and Renovate health
(`observed_repositories`), each thread's state, author, draft flag, target branch, reopen and
ready-for-review times and every reply from accounts the forge does not mark as bots
(`observed_threads`, closed ones for 30 days so a reopening is recognized), and the freshness of
each signal (`observation_signals`: `threads`, `comments`, `reviews`, `targets` and `renovate`, each with its
enrollment, last attempt, last success, status and a trusted detail). The status is `current`,
`catching_up`, `unknown` (read, but no Renovate dashboard found), `unsupported`, `failing` or
`not_observed`; the last two keep the last success as it was. A failed read keeps the evidence and
marks its signal `failing`; credentials that cannot observe mark it `unsupported` and retry daily.
Adapters report a listing with more entries than one listing reports as an error of its own
(`ForgeError::TooLarge`), distinct from outages, rate limits and rejected credentials. A read of one thread's history, reviews or target that fails for that thread alone,
such as a conversation over the listing limit, is noted on the thread (`read_failures`) and retried
after one interval, then twice as long after each further failure, up to the complete-listing
interval. Meanwhile the other threads are read, the thread keeps its signal `catching_up` and the
signal's detail names it. Rejected credentials, rate limits and backoffs stop that kind of read
until the next pass; so does a forge that cannot be reached, which also counts against the thread
it was reading. Observation never writes to a forge and never creates, changes or releases work.

Every reply is kept per thread (`activity`), in time order, as author, time, ID, and for reviews
whether it requested changes. Comments and reviews arrive in separate streams, comments from the
repository's comment listing and the backfill, reviews from per-pull-request review listings that
may run passes later, and listings repeat replies. Classification computes the reply state from the
whole list at every projection: who replied last, the request waiting for someone else on a bot's
pull request, and on a person's thread the latest answer and the author's first reply since.

The invariant: `activity` holds exactly the replies recorded, each once, less those a complete
listing of their stream no longer reports; nothing is summarized. So classification does not
depend on the order or the passes in which the streams arrived, or on when a reopening or
readiness became known. A property test delivers the two streams separately, out of order, with
repeats and dismissals, and learns a reopening at a random point, then compares the stored replies
and classification with the whole history.

A thread with more than 500 recorded replies (`StoredThread::REPLY_LIMIT`) drops them and is marked
`replies_overflow`: it gives no item rather than one derived from part of its history, records
nothing more, and the `comments` signal's detail names it. This lasts until the thread is forgotten
or people's activity is enrolled afresh. Such open conversations are rare, and a mark is easier to
trust than a summary.

### People and bots

An account counts as a bot when the forge marks it (GitHub's `Bot` type, Gitea's `Bot` user type,
the system accounts with negative IDs on Forgejo and Gitea, such as the Actions user, or a `[bot]`
suffix), when it is ArtiDezi's `bot_login`, or when the forge's `automation_logins` lists it.
Forgejo has no bot mark at all, so updater accounts there must be listed. Bots' comments and reviews
are not stored as replies.

### Classification

Every open thread of a watched repository is classified for each project that watches it with
`people` on; the subject is `people:<project>/<repository id>#<number>`. ArtiDezi's own proposals
have items of their own and are skipped. ArtiDezi's [improvement issues](improvements.md), the
issue numbers its improvement rows recorded, are read like bots' pull requests in every step
(enrollment, backfill, catch-up after a listing too large, and overflow); recording a row marks an
already stored thread's history for reading, since it was taken for a bot's issue until then.

- A pull request from a bot gives `changes_requested` or `bot_comment` from the first reply by a
  person after it opened, was reopened or left draft until a different person replies; the reply
  after that answer asks again, while follow-ups within one person's run neither ask nor answer. A
  change request always asks: it starts a request of its own when nothing waits, also right after
  its author answered someone, and marks a waiting one. Otherwise it gives `uncovered_bot` when no
  `assess` handler of the project matches its author and title, or it targets another branch than
  the configured one. A request still unanswered at enrollment counts too, waiting from
  enrollment. A bot's issue, such as a dashboard, and a bot's draft give nothing.
- An improvement issue gives `bot_comment` ("Reply on improvement issue") like a bot's pull
  request, and nothing else: never `uncovered_bot`, since its fix has items of its own. It stands
  on its own, also while a fix PR is open, and ends with a reply from someone else or the issue's
  close.
- A thread from a person waits from the earliest of its opening, reopening, leaving draft and its
  author's comments that no other person has answered since. Activity before a reopening or before
  a draft became ready is ignored. Drafts give nothing. A wait that began before enrollment is
  `backlog` from enrollment. A wait that began by opening, reopening or leaving draft is
  `new_issue`, `new_pull_request`, `reopened` or `ready_for_review`; one that began with the
  author's own comment gives nothing until it has lasted `unanswered_days` (three by default), then
  `unanswered`. Once a wait has lasted that long, counted from enrollment for backlog, the item's
  details mark it `waiting_for_reply` and it shows as "Waiting for a reply". That is a display field: the reason stays, so the
  revision, snoozes and digests' New markers are unaffected by age alone.

These items have the `people` kind and the `people_seconds` grace (an hour by default), so a quick
answer keeps them off the page. Reopening, leaving draft and turning into a draft are recognized from
consecutive listings: a thread opened and made ready between two passes is simply new, and a close
and reopen between two passes is missed. Listings report only a thread's latest update, not when it
was reopened or left draft, so such a change counts from the earliest it can have happened: the
previous listing, allowing for clock differences, or the latest update listed before. A later edit,
such as a new title, thus hides no reply made in between; a wait may start up to one interval early.
Forgejo and Gitea report a work-in-progress title prefix as a draft.

### Renovate health

Renovate rewrites its Dependency Dashboard only when its content changes and writes nothing to the
forge on a run that changes nothing, so no listing can tell that it ran. Health is therefore derived
from what Renovate itself leaves, from threads whose author is a bot:

- the open issue titled `Dependency Dashboard`, the newest if several;
- an open `Action Required: Fix Renovate Configuration` or `Action Required: Add missing
  credentials` issue;
- ERROR lines mentioning configuration under the dashboard's `## Repository Problems`, at most five,
  kept as untrusted text;
- the latest update to the dashboard or to a pull request by the dashboard's author. It is kept
  with that author across checks (`RenovateHealth::author`), so forgetting closed pull requests
  after 30 days never moves it back; a different author starts over.

A configuration issue or problem gives `renovate:<project>/<repository id>:config`
(`renovate_config_error`) from when it was first seen; no activity for `renovate_stale_days` (30 by
default) gives `…:run` (`renovate_stale`, shown as "No recent Renovate activity": inactivity, not
proof that Renovate stopped). Both are Stuck items with the Stuck grace and never start
before enrollment. Without a dashboard or configuration issue, the `renovate` signal is `unknown`:
not healthy, and no item. A repository whose dependencies rarely change can look stale.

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

### What the implementation costs

A quiet pass makes two requests per repository, every ten minutes by default: the issue listing and
the comment listing. Changes add one review listing per changed open pull request and one read of
the pull request alone per changed bot pull request that discovery has not listed since, enrollment
adds one comment read per older thread with comments, and the daily complete listing reads every
open thread in pages. Renovate health needs no request of its own, so a repository observed only
for Renovate costs the issue listing alone. Each adapter declares its support
(`ObservationSupport`):

| | Forgejo and Gitea | GitHub App |
| --- | --- | --- |
| Listings | `/issues?since=` (update time, every state) and `/issues/comments?since=`, 50 per page, complete only while `X-Total-Count` stays the same | `/issues?since=` and `/issues/comments?since=`, 100 per page, newest first by creation so updates cannot skip a page |
| Conditional requests | None: the API sends no validators | `If-None-Match`; an unchanged listing keeps its URL, because the watermark only moves with news, and a 304 does not count against the rate limit |
| Credentials | The forge token | A separate one-repository token with Metadata, Issues and Pull requests read; without Issues: Read on the installation every signal is `unsupported` |
| Bots | Gitea's `Bot` user type and negative IDs; Forgejo marks none | The `Bot` user type |
| Drafts | Work-in-progress title prefix | The draft flag |
| Limit per listing | 2,000 entries; a larger `X-Total-Count` is refused at the first page | 2,000 entries, refused after 20 pages |
| Target branch | `/pulls/{number}` | `/pulls/{number}` with the observation token, conditionally |

The [fake adapter](../../crates/forge/src/fake.rs) supports observation for tests; other adapters
report it unsupported.

## Subscriptions

Implemented so far: digests by email or ntfy, with a name, a destination, a daily, weekly or
immediate schedule, a scope, kinds, an optional reminder interval and an option to list only new
or changed items; see [Digest implementation](#digest-implementation). The rest of this section is the full proposal.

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

The From people tab can snooze its displayed items in one action, with the same duration choices as an individual snooze.
The form identifies each displayed episode and revision.
When submitted, the controller rechecks the user's grants and the items' eligibility and snoozes.
In one SQLite transaction, it saves an ordinary snooze for each item that still belongs
on the tab with the submitted episode and revision.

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

Proposed: coverage is computed per repository and kind from enabled users with current grants,
matching subscriptions and usable destinations, and administrators see gaps, such as a project whose
subscriptions only cover updater health.

Implemented: the per-user preview, **What can I stop watching?** (`/account/coverage`, linked from
the Account page's Notifications section). It answers one question per repository: would ArtiDezi
still tell this user what watching it on the forge shows? Unwatching stays the user's own action on
the forge; the page changes nothing there.

[`coverage::preview`](../../crates/orchestrator/src/coverage.rs) builds one row for every
repository of every project the user can read, grouped by project; a repository in two projects has
a row in each, since items and subscription scopes are per project. It reads configuration and
SQLite only: the observation inventory and signals, the count of open threads marked
`replies_overflow` (a column of its own, so the count parses no thread data), open sources whose
latest task is a dry-run assessment, the instance's pause, and the user's subscriptions with the
latest digest of each, however many digests other subscriptions sent since. It makes no forge
request. Grants are applied when the page is built, like on the Attention page.

A row needs these kinds: **Needs a decision** and **Stuck** always (manual tasks, assessments and
Renovate problems), and **From people** when the project observes people. System items are
instance-wide, offered to administrators only, and never decide a row. Columns and their checks:

- **Decisions & stuck**: the repository is in the project's `pull_requests.repositories`
  (otherwise nothing of it is observed); with `assess` handlers, none is in dry run (a dry run
  raises no review or merge item) and automatic work is not paused (discovery assesses nothing
  new meanwhile). An open source whose latest task is a `shadow` assessment awaiting review or
  done, without a hold, pause or target conflict, gives no item either: switching a handler to
  `publish` does not assess a head again, so such sources keep the row on **Keep watching** until
  someone evaluates them again (linking to Incoming changes) or they close. Without `assess`
  handlers bot pull requests arrive as `uncovered_bot` From people
  items, so that alone is not a gap. Discovery's own failures are not recorded durably yet, so this
  column reflects configuration and the pause only.
- **From people**: the project observes people; the `threads` signal is fresh and the repository is
  enrolled; people's activity is enrolled (`people_enrolled_at`); `comments`, `reviews` and
  `targets` are fresh (an unread target counts as the configured branch, so a retargeted bot pull
  request would miss its `uncovered_bot` item meanwhile); and no open thread has dropped its
  replies.
- **Renovate**: the `threads` signal is fresh, since health is derived from the stored threads;
  the `renovate` signal is fresh; and a Dependency Dashboard is stored. `unknown`, or a `current`
  signal from an `Action Required` issue alone, counts as not covered: without a dashboard
  ArtiDezi cannot tell a stopped Renovate from a quiet one. A project that turns `renovate`
  observation off chose so, for example where Renovate does not run: the column is neutral and
  decides nothing.
- **Your digests**: the subscriptions whose scope includes the project, with the needed kinds they
  include and whether they deliver. A subscription delivers when it is enabled, its schedule,
  scope and destination are known, its own destination (email or ntfy) is configured and the
  account has its address or topic, no delivery failure is
  recorded on it (`last_error`, cleared by the next accepted message, so it outlives a forgotten
  batch), and its latest digest neither failed nor waits for a retry.

A signal is fresh when its status is `current` and its last success is at most three observation
intervals old (`interval_seconds`, at least 30 minutes); `renovate` may also be one
`renovate_interval_seconds` older. `catching_up`, `unsupported`, `failing`, `not_observed`, a
missing signal or a repository not read yet are behind. A failing listing is reported once, in each
column that depends on it.

Each problem is a reason with a verdict and, where one exists, a link to fix it. The worst reason
decides the row, in this order:

1. **Your choice**: no subscription includes the project, and an enabled one chooses its projects
   ("Only…" or "All except…"). This outranks everything, since the user does not want this
   project's items. Paused subscriptions are no choice.
2. **Keep watching: not observed** (or **not fully observed**, **assessments are a dry run**,
   **Renovate health unknown**): configuration leaves out what watching shows, open pull requests
   keep a dry-run assessment, or threads too long to follow give no item. Links lead to the
   project on the Projects page, its changes on Incoming changes or Renovate's dashboard
   documentation.
3. **Keep watching: observation is behind**: a needed signal is not fresh, or automatic work is
   paused (linking to Workers).
4. **Keep watching** because a subscription that would cover a missing kind is paused, cannot be
   sent or failed (linking to Notifications), or was saved by a newer controller (linking to its
   form).
5. **Add “…” to a digest**, naming the missing kinds and linking to a delivering subscription's
   form, or **Add a digest** when none includes the project.
6. **Safe to unwatch**: no reason at all.

Anything the preview cannot confirm fails closed: unknown statuses, schedules, scopes or digest
states never count as covered.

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
- A crash after the mail or ntfy server accepts a message can cause a duplicate.
- Delivery failures show on the Account and Attention pages, not through the failing channel.

A controller that is down cannot report itself. Monitor it externally.

### Digest implementation

Subscriptions ([`attention_subscriptions`](../../crates/store/src/migrations/0019_attention_digests.sql))
belong to an account ID and survive account reconciliation; every change increments their
`version`, and forms carry it, so a stale form or a change from another window is refused. Each
subscription has a `destination`, `email` or `ntfy`
([migration](../../crates/store/src/migrations/0023_subscription_destinations.sql); earlier
subscriptions are `email`). The address or topic is the account's `email` or `ntfy_topic` in
`ui_access`, read from configuration at each attempt. The form offers only the destinations that
are configured and that the account has; a subscription whose destination went away is kept, shown
as not sent, and never switched to the other one: its edit form names the missing destination and
preselects nothing, so saving needs an explicit choice.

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
deleted or paused, the account disabled, or its destination unconfigured or without the account's
address or topic. Before the
message goes to the mail server, a conditional update releases the batch only if it is still
pending, its subscription still exists, is enabled and has the version the message was built from,
and the account is still enabled at the same revision; it records that version and the address
(or `ntfy:<topic>`) on the batch. If anything changed in the meantime, the attempt is built again, so a deletion, pause or
edit during preparation is never missed. The items are those eligible and unresolved, visible to the account's current
grants (System and instance items for administrators only), in the subscription's kinds and scope,
and not snoozed by the user. An item is new when `attention_deliveries` has no row for its subject
and episode in this subscription, or one with an older revision. No new item cancels the batch as
"Nothing new." Episodes never delivered sort first, then revised items, then unchanged ones, each by
age, so a daily revised item cannot crowd out a never-delivered one; the per-message cap cuts the
rest, which are not recorded as delivered. Only after the SMTP or ntfy server accepts the message does one transaction mark the
batch sent and record the listed items' revisions. Delivery rows of items forgotten after 30 days
are removed.

`only_new` ([migration](../../crates/store/src/migrations/0024_subscription_only_new.sql); earlier
subscriptions are off) makes a digest list only the new items (never delivered or revised since)
and count the rest of what is open as "N more open on the Attention page"; kind counts in the
subject and the ntfy title count only the new ones, and nothing is marked New, since everything
listed is. Such a subscription never reminds: the form hides reminders, the server stores none,
and `reminder_due` ignores one stored by other means.

Turning it on must not send the backlog as new, and neither must widening the scope or kinds later.
The baseline reuses the delivery records instead of a separate watermark: when a subscription is
saved with `only_new`, [`digests::baseline`](../../crates/orchestrator/src/digests.rs) takes every
item it now includes (eligible, unresolved, visible to the account's current grants, in kinds and
scope; snoozed or not) that it did not include before, or all of them when it did not list only new
items before, and the store records them as delivered at their current revision in the same
transaction as the subscription's change. An existing record is kept, so an item delivered before
at an older revision still counts as changed, and items the previous settings already included
keep their state: a new item waiting for the next run is still sent. Items in their grace period
are left out and become new when they appear. Since the change increments the version, a batch
built before it is not released and is built again with the baseline. The baseline is computed just
before the write: an item that appears in between is sent as new, which it is. Turning the option
off needs nothing; the records only decide what is new. A grant added later is not a subscription
change: its open items count as new once.

**Send test** (`POST /account/notifications/test`, CSRF-protected like the other actions) builds a
message with [`digests::test_digest`](../../crates/orchestrator/src/digests.rs): the same selection
and renderers from one read transaction, marked "[Test]", and listing everything open when nothing
is new (as a reminder when `reminder_due`). Like a batch's claim, `digests::send_test` checks, in
the same blocking call that then invokes the transport, that the subscription still has the version
and the account the enabled revision it was built from (grant changes bump the revision); otherwise
nothing is sent and the test is built again, up to three times. As for batches, no lock is held from
the check through the send, so a change in that short interval is not caught. It writes nothing: no
batch, delivery record, `last_sent_at`, `last_error` or next run, so it neither affects nor counts
toward a real digest's rate limit. It refuses another account's subscription and a destination that
cannot be used, as a batch would be cancelled. The UI sends it through the same transport as
scheduled digests and reports the outcome on the card. One test per subscription a minute, sent or
failed, is enforced in memory, so a restart resets the limit.

The server runs scheduling and delivery every 30 seconds on the blocking pool with the
[state handle](../../crates/orchestrator/src/state.rs): never inside the serialized controller
operation, and each database call holds the connection lock only for its own queries, so the SMTP
exchange holds no lock. It does not consult the automatic-work pause and makes no forge request.
SMTP uses lettre with rustls, the AWS-LC crypto provider and the platform verifier. Messages
carry `Auto-Submitted: auto-generated`, a per-instance `List-Id`, a `Date` and their own
`Message-ID` (128 random bits under the sender address's domain, as receiving spam filters expect
one), and headers are built only from trusted text. A printable-ASCII `from_name` is sent as plain
words or a quoted string. Other names use an RFC 2047 encoded-word, since filters count base64 for
plain-ASCII text against a sender.
Both transports sit behind one `Transport` interface, which routes each rendered message to the
transport of its destination.

### ntfy

[`digests::ntfy`](../../crates/orchestrator/src/digests/ntfy.rs) publishes with ureq (rustls, the
platform verifier) to the configured server's root URL, using ntfy's JSON API, so titles and bodies
need no header encoding. It authenticates with a bearer token or basic credentials from the secrets
directory, sends them only to that server (redirects are not followed, proxy environment variables
are ignored) and keeps them and the topic out of debug output. A 2xx reply is acceptance only when
its body is ntfy's JSON reply with a message `id`; any other 2xx, such as a sign-in page, is a
permanent failure. 408, 429, 5xx and transport failures are temporary and retried like SMTP 4xx;
every other status is permanent, with ntfy's own `error` text, plain and capped, in the failure. The
timeout is capped at 120 seconds because push and email batches share one delivery pass.
Configuration requires credentials, HTTPS except on a loopback address, valid topic names other than
ntfy's reserved ones (`DefaultDisallowedTopics`) and a topic per account: topic names are
disclosure, so topics must be readable only by their person, which only the server can enforce.

## Message content

Every `action` item in a message is rendered by the controller, grouped by project, one line each:
project, kind, age and link. Untrusted text is quoted, length-capped and escaped: control characters,
HTML, embedded links and images, and anything that could inject mail headers. Schemes and host
names are broken up so that clients do not turn them into links, in both parts of an email and in
ntfy: the dots of a host name (the ASCII one and those IDNA treats as dots) and of an IPv4 address
become U+22C5 DOT OPERATOR, and the colon of any `scheme://`, or of a known scheme such as `http`,
`mailto`, `javascript` or `data` in any case followed by something other than whitespace, becomes
U+2236 RATIO (`https∶//example⋅com`, `http∶192⋅0⋅2⋅1`). A protocol-relative `//host` starts with
U+2215 DIVISION SLASH instead (`∕/example⋅com`). Brackets (`example[.]com`),
`hxxp`, zero-width characters and the dot look-alikes that filters fold back into a dot (U+2024 ONE
DOT LEADER, U+00B7 MIDDLE DOT) are avoided: rspamd's `URL_OBFUSCATED_TEXT` scores such text as a
hidden link. The two characters have no compatibility decomposition, so neither Unicode
normalization nor IDNA turns them back into a link.

The ntfy message ([`digests::push`](../../crates/orchestrator/src/digests/push.rs)) is shorter. The
title is built from trusted text only and ordered like the email subject: "N need attention (M new)
· ArtiDezi `<instance>`", without "(M new)" when all N are new, or "Reminder: N still need
attention · ArtiDezi `<instance>`". The plain-text body (`markdown: false`) starts with the kinds'
summary and the subscription's name, then lists items under `<project>:` headings with what is
needed, the label, the untrusted title (defanged and capped at 80 characters) and "open `<age>`".
`[New]` marks new items whenever the title says "(M new)", even when the older ones are cut. At most
`max_items_per_message` items (10 by default) are listed, and the body stays under 3,800 bytes,
below ntfy's default 4,096-byte message limit, past which ntfy turns a message into an attachment
or refuses it. Items are cut in selection order, so never-delivered ones are the last to go; what
is cut is summarized as "…and N more on the Attention page" and not recorded as delivered. The
click URL opens the Attention page and one view button, "Settings", the notification settings.
Priority is kept simple and judged on the items shown: 4 (high) when a new one is a question
("Answer needed") or a system problem, 2 (low) for a reminder, 3 (default) otherwise. The tag is
`bell`, or `repeat` for a reminder.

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
Needs a decision, From people, Stuck, System (administrators only) and Snoozed, and items grouped by project with a
controller-built link, a status pill, the escaped untrusted title, the age and a snooze control. The
snooze control works without JavaScript. Grants are applied when the page and badge are built and
again when a snooze is posted; posting requires the session's CSRF token and read access. A short
note shows when the user's digests were last sent and run next, or that the last one failed.

## Phases

1. Items of the first kinds and the Attention page. Everyone can see what would be sent.
   **Implemented**, except durable forge and discovery failure outcomes for System items.
2. Subscriptions: email digests with the factual renderer and per-item snoozes, on daily, weekly or
   immediate schedules with optional reminders, then ntfy as a second destination (**implemented**).
3. Observation-only human activity and updater health, then the per-user coverage preview
   (**implemented**). Users can now stop watching repositories one at a time. Coverage gaps for
   administrators remain proposed.
4. Optional model commentary; later, read-only query tools scoped to the user's grants and a
   two-way chat integration.
