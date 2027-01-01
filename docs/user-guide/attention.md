<!--
SPDX-FileCopyrightText: 2026 Slavi Pantaleev

SPDX-License-Identifier: Apache-2.0
-->

# Attention

The **Attention** page lists what needs a person across the projects you can read. It is the first
navigation entry, and `/` opens it. The badge next to it counts the items you can see that are
neither snoozed nor still within their grace period.

Most automated work needs nobody: an update is assessed, approved or merged, and its forge
notifications only report what already happened. Attention shows the rest, such as a change that
waits for your review or merge, a question from the agent, or a retry that keeps failing. A problem
that recovers by itself within its grace period never appears.

## Reading the page

The strip at the top summarizes work in your projects: tasks working, waiting for CI and waiting to
retry, the oldest automatic wait, and how many configured workers are online. The worker count links
to the [Workers](operations.md#investigate-stuck-work) page.

Items are grouped by project, oldest first, under these tabs:

| Tab | What it lists |
| --- | --- |
| **Needs a decision** | Something only a person can move on: an agent's question, a used-up run budget, a delivery that stopped, a hold ArtiDezi cannot classify, an adaptation PR waiting for review, including one ArtiDezi was to merge but no longer can (its merge was switched off, needed your authorization or was refused), a finished assessment whose source PR still waits for someone to merge it, or an [improvement](improvements.md#attention-and-digests) fix PR or issue that waits for a person |
| **From people** | What people did in the repositories your projects discover pull requests in, and nobody answered yet: a new, reopened or ready-for-review issue or pull request, a comment or change request on a bot's pull request, a bot's pull request that no handler assesses, and a thread whose author has waited for a reply (see [From people](#from-people)) |
| **Stuck** | Automatic waits and retries that have not recovered within their grace period: delivery retries, failed runs and temporary blockers being tried again, failed checks being rechecked, CI waits, changes waiting for a rebase, and adaptations waiting to merge automatically. Also [Renovate problems](#renovate-health): **Renovate config error** and **No recent Renovate activity** |
| **System** | Instance problems, for administrators only: a worker pool with waiting work that no worker can take, because its workers are offline, quarantined, cooling down, waiting for disk space or never connected, or the online ones lack the harness, version or tags the work requires |
| **Snoozed** | Items you snoozed, with when each snooze ends |

Each row links to the task, or to the incoming change or [improvement issue](improvements.md#the-improvements-panel-and-page)
when no task exists yet; both are named by their repository and number. Rows from observation link
to the issue or pull request on the forge, marked with ↗, in a new tab. A pill says what is needed,
for example **Review needed**, **Merge needed** or **Resume or close**. The quoted text in italics
is the PR or issue title from the forge, or the first line of a manual task; it is untrusted and shown only as a reminder. The age counts from when the problem began, not from when
it became visible.

An item continues while its subject stays unresolved: retries, rebases and new tasks for the same
change keep the same item, so it is not reported again. It disappears once ArtiDezi observes that
the problem ended, for example when the source PR is merged or closed. A change that a person paused
on **Incoming changes** is deliberate and produces no item. A change assessed in dry run produces no
**Review needed** or **Merge needed** item: ArtiDezi published nothing for it, so handle its PR as
usual. A dry run that needs you for another reason, such as a question or a failed run, still
appears. Pausing automatic scheduling on **Workers** does not hide items: the page keeps updating
from ArtiDezi's own records, without forge requests.

## From people

ArtiDezi reads the issues, pull requests, comments and reviews of every repository listed under a
project's `pull_requests.repositories`, so that you can stop watching repositories where bots open
most pull requests and still learn what people did there. It only reads: nothing it sees starts an
assessment, and it never comments, labels or mentions anyone on the forge. Reading continues while
automatic work is paused.

| Pill | When |
| --- | --- |
| **New issue**, **New pull request** | A person opened it, and nobody else has answered |
| **Reopened** | A closed issue or pull request was opened again, and nobody has answered since |
| **Ready for review** | A person's draft pull request left draft (on Forgejo and Gitea: lost its `WIP:` prefix) |
| **Reply on improvement issue** | A person commented on one of ArtiDezi's [improvement issues](improvements.md#attention-and-digests); it stays until someone else answers or the issue closes |
| **Comment on bot PR**, **Changes requested** | A person commented on or reviewed a bot's pull request; it stays until someone else answers or the pull request closes. Requesting changes asks again even right after answering someone |
| **Bot PR, no handler** | A bot opened a pull request that no `assess` handler of the project takes, for example a bot no handler names or another target branch |
| **Waiting for a reply** | The author has waited three days for anyone but themselves and bots, for example after replying to a maintainer's question, or since opening it |
| **Open, no reply** | Backlog: it was already waiting when ArtiDezi started observing the repository. After three days of observation it shows **Waiting for a reply** too |

An item ends when someone other than the author answers with a comment or a review, or when the
issue or pull request is closed. A new issue that nobody answers shows **Waiting for a reply**
after three days. It is still the same item: a snooze of it holds, and digests do not list it as
new again. Drafts, also bots', give no item until they are ready, and what was said on a draft
ends when it becomes ready.
The age counts from when the wait began, for backlog from when observation began.

A deleted comment no longer counts once ArtiDezi reads the conversation again. Forges do not list
deletions, so it does so when a listing reports fewer comments than before. Forgejo does not mark
the thread as updated when a comment is deleted, so there this happens at the daily complete
listing, or sooner when the thread changes otherwise. A comment deleted and another added between
two listings of a thread leave the count unchanged and are not noticed.

When ArtiDezi starts observing a repository, it reads only what is open then: what happened earlier
stays silent. Open threads still waiting for an answer become **Open, no reply** items, a person's
unanswered comment or change request on a bot's open pull request is listed, and so is a bot's open
pull request without a handler, each from that moment on. Before an older thread's earlier
comments and reviews are read, ten threads per pass, it gives no item. Neither does a conversation
with more than 500 replies from people: ArtiDezi does not keep them, and does not guess.

### Bots

Pull requests and replies from bots do not count as people's activity. GitHub marks GitHub App
accounts such as `renovate[bot]`, Gitea marks bot users, and the system accounts of Forgejo and
Gitea, such as the Actions user, count too. Forgejo marks nothing else, so name the accounts your
updaters use on each forge:

```yaml
forges:
  forgejo:
    provider: forgejo
    bot_login: artidezi
    automation_logins: [renovate, dependency-bot]
```

Logins are compared ignoring case. ArtiDezi's own `bot_login` always counts as a bot, and its own
proposals have their own items.

### Renovate health

From each repository's Renovate Dependency Dashboard and Renovate's own issues and pull requests,
ArtiDezi lists under **Stuck**:

- **Renovate config error**: Renovate opened an "Action Required: Fix Renovate Configuration" or
  "Action Required: Add missing credentials" issue, or its dashboard lists an ERROR about
  configuration under "Repository Problems". The first such line is quoted.
- **No recent Renovate activity**: neither the dashboard nor any pull request of its author changed
  for `renovate_stale_days` (30 days by default). ArtiDezi cannot see Renovate's runs, only what
  they change: a run that finds nothing to do writes nothing. So this item does not prove that
  Renovate stopped; it can also mean that a repository's dependencies did not change for that long.

Only a dashboard opened by a bot counts, with its default title `Dependency Dashboard`. Without one,
ArtiDezi does not know whether Renovate works there, and lists nothing.

### Settings

The defaults:

```yaml
instance:
  attention:
    grace:
      people_seconds: 3600          # an answer within an hour keeps an item off the page
    observation:
      interval_seconds: 600         # how often each repository is read
      full_reconciliation_seconds: 86400
      unanswered_days: 3
      renovate_interval_seconds: 21600
      renovate_stale_days: 30
```

A project can turn either part off, use its own wait for a reply and its own grace period:

```yaml
projects:
  application:
    attention:
      observe:
        people: true
        renovate: false
      unanswered_days: 7
      grace:
        people_seconds: 7200
```

Intervals are at least 60 seconds and at most 90 days; day counts are 1 to 365. When no project
that watches a repository observes people, only its issues and pull requests are listed: no
comments, reviews or target branches. When a project observes people there again, their activity
starts afresh as on a new repository: what is open then is listed from that moment. A repository that no project observes any more is forgotten; observing it again starts afresh. On GitHub, the App
installation needs **Issues: Read** (see [GitHub enrollment](github-enrollment.md#prepare-an-app));
without it, nothing is observed there.

## Snoozing

**Snooze 7 days** hides an item from your page, your badge and your [digests](#digests). The ▾ next to it offers **1 day**,
**7 days**, **30 days** and **Until it changes**. Snoozes are personal: other people still see the
item. Any snooze ends early when the item changes, for example when a retried run fails for good and
the item moves from **Stuck** to **Needs a decision**, or when the problem ends and later returns.
A timed snooze ends by itself; nothing on the forge needs to happen. Snoozing needs only read access
to the project. **Unsnooze** on the **Snoozed** tab shows the item again right away.

On **From people**, choose **Snooze all for 7 days**, or choose a duration from its menu, and confirm.
The menu offers the same choices as an individual snooze, including **Until it changes**.
This snoozes the items shown on that page across every project you can read.
Items that appear or change after the page loads remain visible when eligible.
Use **Unsnooze** on the **Snoozed** tab to restore an item before its snooze ends.

## Grace periods

An item appears once its problem has lasted for its kind's grace period. The defaults are:

```yaml
instance:
  attention:
    grace:
      decision_seconds: 900      # 15 minutes
      stuck_seconds: 86400       # a day; automatic waits often recover by themselves
      system_seconds: 1800       # 30 minutes
      people_seconds: 3600       # an hour; see From people
```

A project can override the decision, stuck and people periods, for example for a repository whose CI takes
hours:

```yaml
projects:
  application:
    attention:
      grace:
        stuck_seconds: 172800
```

Each period can be at most 90 days. Changes apply on the next maintenance pass after a restart.

## Digests

ArtiDezi can send you a digest of what needs you, by email or as an [ntfy](https://ntfy.sh/) push
message, so you do not have to keep the page open. Set it up under **Account › Notifications**.
Digests go to the email address or ntfy topic the operator set for your account; you cannot change
them yourself. The section names them, and says so when your account has neither or the operator
has not configured email or ntfy (see [Email digests](operations.md#email-digests) and
[ntfy digests](operations.md#ntfy-digests)).

Each **subscription** has:

- a **name**, shown in the digest;
- **Send to**: **Email** or **ntfy**, whichever is set up for your account (see
  [Email or ntfy](#email-or-ntfy));
- **When**: daily at a time of day, weekly on a day at a time (both in your time zone, from
  **Account › Time zone**), or **As soon as something new appears**;
- **Projects**: all projects you can read, now and later, only the ticked ones, or all except the
  ticked ones;
- **Include**: **Needs a decision**, **From people**, **Stuck** and, for administrators,
  **System**, and whether to **List only what’s new or changed** (see
  [Only what’s new or changed](#only-whats-new-or-changed));
- **Reminders**: off, or every 1 to 30 days (see [Reminders](#reminders)).

You can have several, for example decisions from every project as soon as they appear, stuck items
of one project after work and everything else weekly. New accounts start with none; **Add a daily
digest** suggests one with **Needs a decision**, **From people** and **Stuck**. Subscriptions created
before **From people** existed keep the kinds they had: tick **From people** to add it. **Pause** stops a subscription without losing it; **Resume** schedules its
next run from then on.

### When a digest is sent

A digest is sent only when at least one of its items is new to that subscription: it has never
appeared in one of its digests, or it changed since (it moved from **Stuck** to **Needs a decision**,
for example, or the problem ended and came back). It then lists everything still open in its scope,
grouped by project, with new items marked **New**. When nothing is new, nothing is sent: an item
stays in later digests only alongside something new, unless the subscription has
[reminders](#reminders). A subscription can instead list
[only what’s new or changed](#only-whats-new-or-changed).

Items appear in digests on the same terms as on the page: after their grace period, only for
projects you can read when the digest is sent, and never while you have them snoozed. A message
lists at most a configured number of items (50 by default) and ends with "N more on the Attention
page"; items left out count as new next time and come first, items never sent before ahead of
items that changed since.

The subject counts what is open, for example "2 decisions needed, 3 from people, 1 stuck · ArtiDezi
production".
Each line says what is needed, links to the item, quotes its title and gives its age. Titles come
from the forge or a task and are untrusted: they are shortened and shown as plain text, and web
addresses, host names and IP addresses in them are broken up so that mail clients do not turn them
into links: their dots become `⋅` and the colon after a scheme becomes `∶`, as in
`https∶//example⋅com/…` or `mailto∶…`, and a link without a scheme such as `//example.com` starts
with `∕`. File names such as `README⋅md` and four-part versions such as `1⋅2⋅3⋅4` are broken up
the same way. These characters only look like a dot, a colon and a slash; unlike `example[.]com`,
spam filters do not take them for a hidden link.

Daily and weekly runs follow your time zone through daylight-saving changes: a time that does not
exist that day (02:30 when clocks jump from 02:00 to 03:00) runs an hour later, and a time that
occurs twice runs once, at its first occurrence. If ArtiDezi was down at the scheduled time, one
late digest is sent when it starts again, not one per missed day or week. Pausing automatic work on
**Workers** does not pause digests.

**As soon as something new appears** is meant for **Needs a decision**, **From people** and
**System**: stuck items usually recover by themselves. When a new item enters the subscription's scope, ArtiDezi waits five
minutes so that items arriving together share one message, then sends the digest. It sends at most
one message per subscription every 30 minutes; items arriving in the meantime wait for the next
allowed message and arrive together. A failed delivery counts toward that limit, so a broken mail
server is not tried more often. The same rule applies as for scheduled digests: a message is sent
only when something is new, and lists everything open. A pending wait survives a restart.

### Only what’s new or changed

Listing everything open suits items that get cleared, such as decisions and stuck work. Activity
from people on a busy public project may never reach zero: dozens of open issues and pull requests
would fill every digest. With **List only what’s new or changed**, a digest lists only the items
that are new to that subscription or changed since it last listed them, and ends with "…and N more
open on the Attention page" for the rest of what is open in its scope. Its subject starts with
"New:" and counts only those items, for example "New: 2 from people · ArtiDezi production"; an ntfy
title reads "New: 2 need attention · ArtiDezi production". A digest is still sent only when
something is new.

What is open when you turn the option on is not sent at all: ArtiDezi counts it as already sent,
without sending anything, snoozed items included, so check the Attention page for decisions that
are already waiting. The same applies when you later widen the
subscription to more projects or kinds: what it includes for the first time counts as sent. From
then on, items that appear or change are listed:

- a new issue or pull request, or one that is reopened or marked ready for review (it gets an item
  again, or its item changes);
- a thread that waits again after someone answered: the author's reply, once it has waited for a
  reply;
- an item that changes what is needed, such as a reply on a bot's pull request that becomes a
  change request, or a stuck item that becomes a decision;
- an item still in its grace period when you turned the option on, once it appears;
- an item delivered before the option was turned on that changed since, which is listed once.

An item counts as changed only when what is needed changes, not when its title changes or it has
waited long enough to show **Waiting for a reply**. The Attention page always lists everything
open. Reminders resend what is open, so they are off with this option: the form hides them.
Turning the option off lists everything open again with the next digest that has something new.

### Email or ntfy

An email digest lists every item (up to the configured limit), with a link to each. An ntfy
message is a short push for your phone or desktop, suited to an immediate subscription:

- Its title counts what is open, like an email subject: for example "3 need attention (1 new) ·
  ArtiDezi production", "3 need attention · ArtiDezi production" when all of them are new, or
  "Reminder: 3 still need attention · ArtiDezi production".
- Its body names the kinds and the subscription, then lists the top items grouped by project, one
  line each with what is needed, the item, its quoted title and how long it has been open. When the
  title counts the new items, they are marked **[New]**. Titles are shortened more
  than in email, shown as plain text (Markdown is off) and their web addresses and host names are
  broken up, as in email.
- It lists at most a configured number of items (10 by default) and stays under ntfy's message
  size limit; the rest are summarized as "…and N more on the Attention page" and count as new next
  time, like items beyond an email's limit.
- Tapping it opens the **Attention** page; its **Settings** button opens your notification
  settings.
- Its priority is high only when it lists a new question waiting for your answer (**Answer
  needed**) or, for administrators, a new system problem. Reminders are low priority, everything
  else, including new reviews and merges, the default.

To receive the messages, subscribe to your topic in the ntfy app or web app on the server the
section names, signed in with the ntfy account the operator gave you. Your topic is private to you:
do not share its name.

Schedules, the 30-minute limit, reminders and retries work the same for both. If the operator
removes your topic or address, or ntfy or email from the instance, the subscription is kept but
not sent, and says why; it is never switched to the other destination by itself. Edit it to choose
one that is set up: the form names the destination that went away and leaves the choice to you.

### Reminders

Without reminders, an item that stays open is mentioned again only alongside something new. With
**Reminders** set to **After N quiet days**, open items are sent again once N days have passed
without a digest: a reminder lists everything still open in the subscription's scope. A reminder
has no **New** markers, and its subject starts with "Reminder:", for example "Reminder: 2 decisions
needed · ArtiDezi production".

- Every digest, a reminder included, restarts the count, so a digest for something new pushes the
  next reminder back.
- Nothing is sent when nothing is open; snoozed items are left out.
- Daily and weekly subscriptions remind at a scheduled run: the first one at least N days after the
  last digest (allowing a few hours for a late one). A weekly subscription therefore reminds weekly
  at most. The late run after downtime reminds when one is due by the time it runs. Immediate
  subscriptions remind once N days have passed, within the 30-minute limit.

### Delivery status

Each subscription's card shows its schedule and reminder interval, **Only new or changed** when it
lists only those, its last run (when it was sent and
how many items were new, that it was a reminder, or that nothing was new), its next run and the last
delivery error. An immediate subscription shows its next run only while a message waits to be sent,
and "Sends when something new appears" otherwise. Paused subscriptions are marked
**Paused**. Each card names its destination, **Email** or **ntfy**. When a subscription cannot be
sent, because its destination is not configured or your account has no address or topic for it,
its card is marked **Not sent** and says why ("Not sent: your account has no ntfy topic") instead
of a next run, and the **Attention** page says "Digests are not sent" and why. The
**Attention** page also notes when your last digest could not be sent. ArtiDezi retries a failed delivery a few times over about an hour and
a half, then gives up until the next run; an immediate subscription's retries also keep to its
30-minute limit. A refusal, such as an unknown recipient or an ntfy server that rejects ArtiDezi's
credentials or does not let it write to your topic, is not retried. Failures are never reported by email.

### Sending a test

**Send test** on a subscription's card sends, right away, what its next digest would contain now,
to its destination, so you can check delivery without waiting for its schedule. Its subject or
title starts with "[Test]" and its first lines say it is a test. When nothing is new, it lists what
is open instead and says whether the next digest would be a [reminder](#reminders) or not be sent
at all; when nothing is open, it says so. It
follows the same rules as a real digest: your current grants, the subscription's scope and kinds,
and your snoozes.

A test changes nothing: the items it lists are not counted as sent, and the schedule, the 30-minute
limit and the card's last run and error stay as they were. The card shows whether the test was sent
or, if not, the mail or ntfy server's error. You can send one test per subscription a minute. A
subscription whose destination cannot be used cannot be tested either; its card says why. If your
access or the subscription changes while a test is prepared, it is prepared again.

## What can I stop watching?

Watching a repository on the forge sends you every update, most of them from bots. Once ArtiDezi
observes a repository and your digests cover it, you can stop watching it there and still learn what
needs you. **Account › Notifications › What can I stop watching?** shows, for each repository of the
projects you can read, whether that is the case. Unwatching remains your own action on the forge:
ArtiDezi only reports its coverage, from its own records, without asking the forge.

Repositories are grouped by project; one used by two projects appears in both, since each project
has its own items and your digests choose projects. Each row links to the repository on the forge
and has these columns:

| Column | What it shows |
| --- | --- |
| **Decisions & stuck** | **Assessed** when the project discovers pull requests here and its handlers publish. **Dry run** is not covered: a dry run raises no review or merge item. That includes open pull requests assessed in a dry run before the handler was switched to publish, until you evaluate them again on **Incoming changes**. **Paused** while automatic work is paused on **Workers**. **Not assessed** when no handler assesses pull requests here; bots' pull requests then arrive as **From people** items |
| **From people** | **Observed** when issues, pull requests, comments, reviews and the target branches of bots' pull requests were read recently. Otherwise why not: **Catching up** while history from before observation began is read, **Stale**, **Failing**, **Unsupported** (for example a GitHub App without **Issues: Read**), **Not read yet**, **Long threads** (threads with more than 500 replies, which give no item), or **Off** when the project does not observe people |
| **Renovate** | **Observed** with the Dependency Dashboard found; **No dashboard**, or why it is behind, as above. **Not observed by choice** when the project turns Renovate observation off, for example where Renovate does not run; that alone keeps nothing from **Safe to unwatch** |
| **Your digests** | Your subscriptions that include the project, with their destination (Email or ntfy) and the kinds the row needs that each includes, whether one is paused, not sent (its destination is not set up) or not delivered, and what is missing |
| **Verdict** | See below, with every reason and a link to fix it |

The verdict:

- **Safe to unwatch**: ArtiDezi observes everything watching would show here, read it recently, and
  a working digest sends you **Needs a decision**, **Stuck** and, when the project observes people,
  **From people**. **System** items never matter here.
- **Add “From people” to a digest** (or other kinds), or **Add a digest**: the link opens the form
  of a digest that includes the project, or a new one.
- **Keep watching**: something ArtiDezi cannot confirm. Either it does not observe what watching
  shows (the repository is not in the project's discovery, the project does not observe people,
  Renovate has no dashboard, assessments are a dry run), observation is behind, or the digests that would
  cover it are paused or cannot be sent. Observation that is behind usually recovers by itself; if
  it stays failing or unsupported, ask the operator. Changing what a project observes is
  configuration, also for the operator.
- **Your choice**: your digests leave the project out on purpose (**Only…** or **All except…**).

Anything unknown counts as not covered. Observation is fresh for three observation intervals (30
minutes by default) after its last successful read; Renovate health also for its own six-hour
check interval. A repository can move back to **Keep watching**, for example after a forge outage
or when an operator changes the project: check the page again before relying on it for long.
