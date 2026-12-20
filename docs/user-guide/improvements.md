<!--
SPDX-FileCopyrightText: 2026 Slavi Pantaleev

SPDX-License-Identifier: Apache-2.0
-->

# Improvements

An assessment of an incoming change often notices debt that does not make the change unsafe: a
setting the new release ignores, a deprecated API that still works, a comment that is now wrong.
With improvements turned on, the assessing agent reports such debt as findings next to its verdict.
ArtiDezi opens a forge issue for each finding and later fixes each issue in a task of its own,
which opens a fix PR for a person to review.

The verdict does not depend on improvements. A safe update is still approved or merged as before;
nothing about findings holds, delays or changes its delivery. An
[adaptation](pr-discovery.md) remains the answer for debt that makes the update unsafe as-is.

Improvements come only from [incoming changes](pr-discovery.md) assessed by an `assess` handler,
not from manual tasks. The [design](../architecture/improvements.md) describes the internals.

## Turn it on

Add an `improvements` block to a project that discovers pull requests with at least one `assess`
handler:

```yaml
projects:
  application:
    improvements:
      level: important           # required: important or thorough
      max_open_fix_prs: 3        # required: fix tasks and fix PRs open at once, 1 to 20
      max_issues_per_review: 20  # optional, default 20, at most 50
      label: artidezi-improvement      # optional, default shown
      report_repositories: [shared-library]  # optional, default none
      instructions: >-           # optional
        Skip cosmetic changes in vendored files.
```

| Key | Default | Meaning |
| --- | --- | --- |
| `level` | required | `important` asks only for debt the assessed change touches or makes worse, and for use of what upstream has deprecated or will remove, also in security-relevant configuration. Other pre-existing bugs are left out, and so are existing limitations, such as an unsupported platform, that the change only detects earlier or leaves undocumented, and security weaknesses, such as an insecure default or example, that the change neither touches nor makes worse, unless they are such a deprecation or removal. `thorough` adds pre-existing bugs and debt the change does not touch, and smaller cleanups such as stale comments and settings without effect |
| `max_open_fix_prs` | required | How many fix tasks and open fix PRs the project has at once; see [Fix PRs](#fix-prs) |
| `max_issues_per_review` | `20` | A guard against runaway output: an assessment reporting more findings has all of them rejected |
| `label` | `artidezi-improvement` | The one label of ArtiDezi's issues and fix PRs. It cannot contain commas. ArtiDezi creates it when missing |
| `report_repositories` | none | `read_only` repositories of the project that may receive issues too. ArtiDezi never changes them, so their issues are [report only](#report-only-issues) |
| `instructions` | none | Trusted guidance added to the level's prompt, like project `agent_instructions`. It cannot widen what ArtiDezi may do |

The block applies to every `assess` handler of the project:

- A `dry_run` handler only shows the issues it would open on its task page. Nothing is written to
  the forge.
- A `publish` handler opens the issues and lets fix tasks publish their PRs. Fix PRs need the
  project effect `publish_adaptation_merge_requests`, which every `publish` handler already needs.

Issues are opened in the project's `read_write` repositories, where a fix can land, and in the
repositories `report_repositories` lists. Debt found in any other repository is shown on the task
page and in the review only. Debt in a dependency's own code, configuration or defaults, such as a
container image's settings, belongs to the dependency, even when an update of that dependency is
being assessed: it is reported in the dependency's repository only when that repository can receive
issues as described above. A repository's own misuse of a dependency is still its own debt.

Debt is judged by released, stable software. The agent is told not to report what only a pre-release
(such as an alpha, beta or release candidate) deprecates or removes, or what can only be fixed with a
pre-release or a future release. A pre-release the project already uses, or the assessed change moves
to, counts as released for that dependency.
To have pre-releases considered, ask for them in `agent_instructions`, which fix tasks see too.

Validate the file and restart the controller. Workers must run the same release as the controller.

### Forge permissions

On **GitHub**, the App installation needs **Issues: Read and write** for every repository that may
receive issues: the project's `read_write` repositories and its `report_repositories`. ArtiDezi uses
a separate one-repository token for issues, with Issues write and Metadata read only.
`artidezi github-check` verifies the permission for those repositories (see
[Prepare an App](github-enrollment.md#prepare-an-app)).

On **Forgejo**, the bot's token needs `write:issue`, which [Installing](installing.md) already
asks for, and the bot needs write access to the repositories.

## Issues

ArtiDezi opens an issue for a finding once the assessment's verdict was delivered: its review was
posted, its source was merged, or its adaptation PRs were opened. An issue is titled after the
finding, carries the label, and its body is written by ArtiDezi from the finding's fields:

- a first line naming the change it was found on and the assessed commit, saying the change was not
  held back for it;
- for debt raised again after its issue was closed: "Previously reported in #N, closed <date>." and
  what is new since;
- **What**, **Why it matters** and **Suggested fix**;
- **Where**, "As of" the assessed commit: each place as a stable anchor, such as a file plus a
  setting, function or heading, linked to that file (and line, when the agent gave one) at that
  commit, so the link stays correct after the code moves;
- the agent's evidence, collapsed;
- "ArtiDezi will open a PR that fixes this issue once #N lands. Close the issue to skip it.", or for
  a report-only issue "ArtiDezi does not change this repository.";
- a hidden marker that ties the issue to its finding.

Before each assessment, the agent sees the label's open issues, so it says "already covered" instead
of reporting the same debt twice. When it has new evidence for one of ArtiDezi's own issues,
ArtiDezi adds it as a comment; it never comments on issues people opened. A finding whose title
equals an open labelled issue's is skipped.

The agent also sees the label's issues closed in the last 180 days, except those a fix PR of
ArtiDezi fixed. It does not report their debt again, and a finding whose title equals such a closed
issue's is not raised again. Several closed issues of one kind, such as the same documentation gap
for different components, tell it to skip that kind of debt in comparable places too.

An opened issue gives no [Attention](#attention-and-digests) item by itself: the fix PR that follows
is what asks for review.

### Skip a finding

To skip a finding, close its issue. Removing the label or deleting the issue does the same.
Closing also tells ArtiDezi not to raise the debt again for 180 days, unless something materially
changes, such as the debt now failing, an announced removal coming close or a security impact
appearing. Then it opens a new issue that names the closed one and says what is new.
ArtiDezi then starts no fix for it, cancels a fix task still working on it, and closes its open fix
PR with "Closed because #N was closed" (or "… no longer carries the label", "… was deleted"). A fix
PR someone else pushed to is left open for a person.

Comments on an issue are context for its fix: the fix task reads the latest 20, as untrusted data.
No comment is a command.

### Report-only issues

Issues in `report_repositories` are only reports: ArtiDezi never fixes them. They stay on the
**Attention** page as **Report only** until someone closes them.

## Fix PRs

A fix starts only once the assessed change has settled: the source PR was merged or closed and none
of its adaptation PRs is still open. So the fix sees the debt on the target branch. If nothing
landed, the fixes start anyway, and the agent is told that the change did not land; much of the
debt may then no longer exist.

Each fix runs as a task of kind **Improvement**, on the current target branch, with the issue's
repository as its only writable repository. The agent is told to fix it with the repository's own
code and configuration and the documented options of its dependencies, never by patching or forking a
dependency (such as a build step that rewrites the dependency's files), and to ask a person when only
the dependency can fix the issue. It is also told not to move a dependency to a pre-release unless the
project already uses one of it or asks for them, and to ask a person when that rules out the fix. Its outcomes:

- **A fix**: ArtiDezi opens a PR titled `Fix #N: <issue title>`, with the label and the body
  `Fixes #N.`, the summary and evidence. Fix PRs are never merged by ArtiDezi: a person reviews and
  merges them. When a fix PR merges, ArtiDezi closes the issue with a comment if the forge did not.
- **No longer applies**: ArtiDezi closes the issue with a comment carrying the agent's explanation
  and the commit it checked.
- **Needs a human** or a failed run: the task waits for a person, as manual tasks do.

When the target moves and a fix PR no longer merges cleanly, ArtiDezi revises the fix on the new
base and updates the PR, at most twice per fix. After that, or when someone else pushed to its
branch, the PR waits for a person.

Before a fix publishes or closes anything, ArtiDezi checks that its issue is still open, labelled and
its own.

### When a fix's verification fails

If the project's verification commands fail on an otherwise acceptable fix, ArtiDezi revises the fix once by
itself, without a setting. The agent gets its previous commits and the end of the failed commands'
output. This helps with mistakes in the fix and with failures of the worker's environment, such as a full
disk or a failed download. If verification fails again, or the revision cannot be queued, the task needs a person.

### The limit on open fix PRs

`max_open_fix_prs` caps the project's fix work. A slot is taken by every fix task that is not
finished and by every open fix PR, also one whose task a person closed. A fix task that needs a
person gives up its slot, unless it has a fix PR or a result still to publish, so one failed fix
does not hold up the project's other fixes. Revising it takes a slot again: the revision is refused
while every slot is taken. Likewise, a fix that failed for a temporary reason before you enabled
`transient_failure_retries` is run again once a slot is free. Fixes are admitted in
batches: all the issues of one assessment together, when they fit into the free slots, so their PRs
usually reach the same digest and can be reviewed in one sitting. A batch larger than the limit
starts with as many fixes as there are slots, once no slot is taken. A later batch never starts
before an earlier one. Fix tasks do not count toward discovery's `max_active_tasks`.

A row that waits for a slot names what holds one and links to it, such as "Waiting for a fix slot:
#16's fix needs a person" or "Waiting for a fix slot: fix PR #45 for #16 is open", with "and 2 more"
when several do. A fix that needs a person is named first, since it keeps its slot until someone
acts on it: its PR, or its result that waits to be published.

## The Improvements panel and page

The task page of an assessment has an **Improvements** panel: one row per finding, with its issue,
its fix PR and a status. Findings that did not become an issue of their own show what happened
instead:

| Status | Meaning |
| --- | --- |
| **Would open** | A dry-run handler assessed the change; nothing was opened |
| **Already covered** | The finding names an issue that is already open |
| **Skipped as duplicate** | An open labelled issue has the same title |
| **Not raised again** | A recently closed labelled issue has the same title |
| **Dropped as superseded** | The assessment was retired before its verdict was delivered; the next one reports the debt again |

A task offered the feature that found nothing says "None found" with the level; one whose findings
were not offered, did not arrive or were rejected says why. The assessment's Activity names the
issue each issue and fix event belongs to, such as "Fix task started for #16", linked to its row in
the panel. A fix task links to its issue and the
assessment it came from ("Fixes #12 · found in Task #31").

The **Improvements** page in the navigation lists every issue ArtiDezi opened in the projects you
can read, with a project filter, search, and **Open** and **Closed** tabs. Its badge counts open
issues. Each row shows one of these, on the panel too:

| Badge | Meaning |
| --- | --- |
| **Waiting** | With the reason: the verdict's delivery, "Waiting for #N to land", "Waiting for a fix slot" with what holds it, an earlier batch, or "Starting soon" |
| **Fix in progress** | A fix task is working on it |
| **Fix ready for review** | A fix PR waits for review |
| **Needs attention** | With the reason: the fix task needs a person, the fix PR was declined or waits for a person, a forge write failed, or the issue is no longer the one ArtiDezi opened |
| **Report only** | The issue is in a repository ArtiDezi does not change |
| **Fixed** | A fix PR merged |
| **Closed**, **Label removed**, **Deleted** | How the issue ended without a merged fix |

Both read only ArtiDezi's records; opening them sends no forge request.

### Try again and Retry publication

**Try again** appears on an Improvements page row whose fix PR was closed without merging or whose
fix task was closed without a fix, for users with write access to the project. It queues a new fix
task for the issue, which joins the next batch and reads the issue afresh. Closing the issue
instead skips the finding. The admin API offers the same as
`POST /admin/v1/improvements/{finding_id}/try-again`.

A fix task that waits for a person with a fix or a "no longer applies" answer offers **Retry
publication** on its task page, as [incoming changes](tasks.md#evaluate-incoming-changes) do. It
delivers the same result again without another worker run, after the same checks as the first
time. A fix task also accepts revision requests.

## Attention and digests

Improvements add these [Attention](attention.md) items, all under **Needs a decision**:

| Pill | When |
| --- | --- |
| **Fix ready for review** | A fix PR is open |
| **Fix needs attention** | A fix task needs a person, a fix PR was declined or left open, a forge write failed, or an assessment's findings were rejected or did not arrive. Problems that leave nothing to act on end by themselves after 14 days |
| **Report only** | A report-only issue is open |

Items are named by their issue, such as `org/app #12` with its title, and link to the fix task or
to the issue's row on the Improvements page.

When a person comments on one of ArtiDezi's issues in a repository your project observes, a
**Reply on improvement issue** item appears under **From people**, until someone else replies or the
issue closes.

[Digests](attention.md#digests) include these items like any other of their kind, so a daily digest
with **Needs a decision** lists the fix PRs waiting for review.

## When the forge points at another instance

An issue number means something only on the forge instance where ArtiDezi opened the issue. If a
forge's configuration changes to another instance (another provider, API base URL or bot login),
ArtiDezi leaves the improvements of the old instance as they are: it sends them no request, opens,
closes and fixes nothing for them, and holds fix results that arrive meanwhile. **Try again**,
**Retry publication** and revision requests of those fixes are refused. Rows note why they wait.
Differences in letter case of the host or bot login, a default port or a trailing slash do not count
as another instance.

Once the configuration points at the original instance again, everything continues where it stopped.
