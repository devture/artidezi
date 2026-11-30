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

**Snooze 7 days** hides an item from your page and badge. The ▾ next to it offers **1 day**,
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
