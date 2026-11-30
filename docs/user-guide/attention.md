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
| **Needs a decision** | Something only a person can move on: an agent's question, a used-up run budget, a delivery that stopped, a hold ArtiDezi cannot classify, an adaptation PR waiting for review, including one ArtiDezi was to merge but no longer can (its merge was switched off, needed your authorization or was refused), or a finished assessment whose source PR still waits for someone to merge it |
| **Stuck** | Automatic waits and retries that have not recovered within their grace period: delivery retries, failed runs and temporary blockers being tried again, failed checks being rechecked, CI waits, changes waiting for a rebase, and adaptations waiting to merge automatically |
| **System** | Instance problems, for administrators only: a worker pool with waiting work that no worker can take, because its workers are offline, quarantined, cooling down or never connected, or the online ones lack the harness, version or tags the work requires |
| **Snoozed** | Items you snoozed, with when each snooze ends |

Each row links to the task, or to the incoming change when no task exists yet. A pill says what is
needed, for example **Review needed**, **Merge needed** or **Resume or close**. The quoted text in
italics is the PR title from the forge, or the first line of a manual task; it is untrusted and shown
only as a reminder. The age counts from when the problem began, not from when it became visible.

An item continues while its subject stays unresolved: retries, rebases and new tasks for the same
change keep the same item, so it is not reported again. It disappears once ArtiDezi observes that
the problem ended, for example when the source PR is merged or closed. A change that a person paused
on **Incoming changes** is deliberate and produces no item. A change assessed in dry run produces no
**Review needed** or **Merge needed** item: ArtiDezi published nothing for it, so handle its PR as
usual. A dry run that needs you for another reason, such as a question or a failed run, still
appears. Pausing automatic scheduling on **Workers** does not hide items: the page keeps updating
from ArtiDezi's own records, without forge requests.

## Snoozing

**Snooze 7 days** hides an item from your page, your badge and your [email digests](#email-digests). The ▾ next to it offers **1 day**,
**7 days**, **30 days** and **Until it changes**. Snoozes are personal: other people still see the
item. Any snooze ends early when the item changes, for example when a retried run fails for good and
the item moves from **Stuck** to **Needs a decision**, or when the problem ends and later returns.
A timed snooze ends by itself; nothing on the forge needs to happen. Snoozing needs only read access
to the project. **Unsnooze** on the **Snoozed** tab shows the item again right away.

## Grace periods

An item appears once its problem has lasted for its kind's grace period. The defaults are:

```yaml
instance:
  attention:
    grace:
      decision_seconds: 900      # 15 minutes
      stuck_seconds: 86400       # a day; automatic waits often recover by themselves
      system_seconds: 1800       # 30 minutes
```

A project can override the decision and stuck periods, for example for a repository whose CI takes
hours:

```yaml
projects:
  application:
    attention:
      grace:
        stuck_seconds: 172800
```

Each period can be at most 90 days. Changes apply on the next maintenance pass after a restart.

## Email digests

ArtiDezi can email you a digest of what needs you, so you do not have to keep the page open. Set it
up under **Account › Notifications**. Digests go to the address the operator set for your account;
you cannot change it yourself. Without an address, or when the operator has not configured email
(see [Email digests](operations.md#email-digests)), the section says so.

Each **subscription** has:

- a **name**, shown in the digest;
- **When**: daily at a time of day, weekly on a day at a time (both in your time zone, from
  **Account › Time zone**), or **As soon as something new appears**;
- **Projects**: all projects you can read, now and later, only the ticked ones, or all except the
  ticked ones;
- **Include**: **Needs a decision**, **Stuck** and, for administrators, **System**;
- **Reminders**: off, or every 1 to 30 days (see [Reminders](#reminders)).

You can have several, for example decisions from every project as soon as they appear, stuck items
of one project after work and everything else weekly. New accounts start with none; **Add a daily
digest** suggests one. **Pause** stops a subscription without losing it; **Resume** schedules its
next run from then on.

### When a digest is sent

A digest is sent only when at least one of its items is new to that subscription: it has never
appeared in one of its digests, or it changed since (it moved from **Stuck** to **Needs a decision**,
for example, or the problem ended and came back). It then lists everything still open in its scope,
grouped by project, with new items marked **New**. When nothing is new, nothing is sent: an item
stays in later digests only alongside something new, unless the subscription has
[reminders](#reminders).

Items appear in digests on the same terms as on the page: after their grace period, only for
projects you can read when the digest is sent, and never while you have them snoozed. A message
lists at most a configured number of items (50 by default) and ends with "N more on the Attention
page"; items left out count as new next time and come first, items never sent before ahead of
items that changed since.

The subject counts what is open, for example "2 decisions needed, 1 stuck · ArtiDezi production".
Each line says what is needed, links to the item, quotes its title and gives its age. Titles come
from the forge or a task and are untrusted: they are shortened and shown as plain text, and web
addresses in them are broken up (`https[:]//…`) so that mail clients do not turn them into links.

Daily and weekly runs follow your time zone through daylight-saving changes: a time that does not
exist that day (02:30 when clocks jump from 02:00 to 03:00) runs an hour later, and a time that
occurs twice runs once, at its first occurrence. If ArtiDezi was down at the scheduled time, one
late digest is sent when it starts again, not one per missed day or week. Pausing automatic work on
**Workers** does not pause digests.

**As soon as something new appears** is meant for **Needs a decision** and **System**: stuck items
usually recover by themselves. When a new item enters the subscription's scope, ArtiDezi waits five
minutes so that items arriving together share one message, then sends the digest. It sends at most
one message per subscription every 30 minutes; items arriving in the meantime wait for the next
allowed message and arrive together. A failed delivery counts toward that limit, so a broken mail
server is not tried more often. The same rule applies as for scheduled digests: a message is sent
only when something is new, and lists everything open. A pending wait survives a restart.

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

Each subscription's card shows its schedule and reminder interval, its last run (when it was sent and
how many items were new, that it was a reminder, or that nothing was new), its next run and the last
delivery error. An immediate subscription shows its next run only while a message waits to be sent,
and "Sends when something new appears" otherwise. Paused subscriptions are marked
**Paused**. When digests cannot be sent at all, because email is not configured or your account has
no address, cards and the **Attention** page say "Digests are not sent" instead of a next run. The
**Attention** page also notes when your last digest could not be sent. ArtiDezi retries a failed delivery a few times over about an hour and
a half, then gives up until the next run; an immediate subscription's retries also keep to its
30-minute limit. A refusal by the mail server, such as an unknown
recipient, is not retried. Failures are never reported by email.
