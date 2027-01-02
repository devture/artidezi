<!--
SPDX-FileCopyrightText: 2026 Slavi Pantaleev

SPDX-License-Identifier: Apache-2.0
-->

# PR discovery internals

[Configuration](../../crates/config/src/model.rs) adds optional `pull_requests` to a project.
[Validation](../../crates/config/src/validate.rs) requires watched writable repositories, explicit
polling/settle/limit settings and ordered handlers. Each handler has a stable ID, exactly one of an
author list, an `author_regex` (anchored to the whole login, case-insensitive) or `catch_all: true`,
an `assess`/`ignore` action, a check gate and instructions. A handler
may select an agent profile already allowed by its project; otherwise the project default applies.
GitHub assessment handlers may independently opt into a frozen structured CI-result snapshot.
Failed Actions job excerpts additionally require a project permit and handler opt-in; neither
context setting alters the check gate.
Author-list and author-pattern handlers may additionally carry a validated `title_regex`, matched
against the forge title after the author match. A catch-all must be last and cannot carry a title
expression. There is no broader expression language or hidden default reviewer.

## Ownership and scheduling

The main maintenance loop calls [discovery](../../crates/orchestrator/src/discovery.rs). Each project's
next scan time is persisted before forge access, preventing rapid retry on process restart. Effective
scan granularity is bounded by the server maintenance tick (30 seconds by default); a shorter project
interval alone cannot create a faster timer. Forced scans bypass the interval only.
The maintenance tick also revisits known unresolved sources at persisted follow-up deadlines,
without listing the repository. A newly observed head is revisited when its settle window ends;
draft or running-check sources are retried every two minutes. Capacity waits first inspect local
task state and make no forge request until a slot opens. Failed direct reads retry on the same
bounded interval. A full repository listing remains necessary to discover new, closed or reopened
sources and heads that change while no follow-up is pending. Validated source-action CI retries
use a separate two-minute cadence rather than the repository scan interval.

Only a global scheduler or administrator scan retires tracking for removed projects; a project-scoped
scan cannot change another project's history. The scanner lists every open PR on explicit
repositories and checks configured target branches. GitHub discovery uses the complete paginated
list to identify new, changed and missing sources before fetching mutable PR details and checks
for candidates. An unchanged, already evaluated head needs only the list; a candidate is fetched
again and validated before task preparation. Other providers may return full details in the list.
The first matching author-and-title handler owns eligibility; a waiting match cannot fall through.
Bot-authored PRs and
`artidezi/` source branches are excluded. Watched forge/repository/target ownership may appear in only
one project. A previously open tracked source missing from the listing is fetched individually;
absence is not proof of closure. Confirmed closed sources with unfinished linked tasks are still
checked until those tasks settle. Closed sources with no active task need no individual fetch:
reopening makes them appear in the open listing. List truncation is an error rather than a silently
complete scan. Each complete listing is also shared with
[attention observation](attention.md#observation), which records the target branches it reports
instead of reading them again.

Tracking lives in [the source and schedule tables](../../crates/store/src/migrations/0002_pr_discovery.sql),
separate from tasks. It retains project/repository/forge identity, PR number/URL, handler, observed head,
head observation time, follow-up deadline/reason, last task, run count, pause flag and status.
Older records without a follow-up field remain readable and gain one on their next full scan.
Repository, author and head
identity are not inferred from untrusted text. A configured title regex is only an additional
narrowing predicate after explicit repository and author scope.
The Incoming changes UI links each tracked source to its latest task. A completed task marks the
source as evaluated when the task's frozen source identity and head match the latest observed head,
or a durable equivalence observation binds that head to its delivered adaptation;
the task can finish between scans without leaving the row labeled as waiting. Source closure and
the Open/Paused/Closed tabs continue to describe the request itself.

## Eligibility and reactivation

| Condition | Behavior |
| --- | --- |
| No discovery, unmatched or ignored author | No task |
| Draft, running checks or unsettled head | Wait without a model call; revisit the known source when due |
| No reported checks after settling | Queue an evaluation; source approval/merge still requires passing checks unless the handler sets `safe_verdict_checks: passing_or_none` |
| All reported checks terminal, including failures | Queue an evaluation; failed CI is evidence for the assessment |
| Existing active evaluation | Do not overlap it |
| Queued evaluation has an old head | Cancel it, refunding its budget charge if no worker leased it; consider the newest head on a later scan |
| Source closed/merged | Cancel queued or leased work, even if evaluations are paused; do not activate again while closed |
| Completed assessment of same head | Keep it; metadata changes do not re-run |
| Previously closed source reopens with a new head | Renew budget and clear the latest-task link and holds other than a person's pause only after the prior task and attempt are terminal and all adaptations are resolved |
| New eligible source head that conflicts with its target (default `target_conflicts`) | No task or budget charge; record the head, target and paths and wait for either to move |
| New eligible source head | Queue within project capacity and the persisted source budget |
| Failed/lost/needs-human work | Hold, and [evaluate again](lifecycle.md#reevaluation) within its limits; a pool can opt into immediate lost and transient retries |
| Temporary blocker reported (`retry_later`) | No new work until its [retry](lifecycle.md#reevaluation) is due or the change differs |
| Delivery interrupted by a temporary failure or restart | No new work; the [delivery retry](lifecycle.md#delivery-retries) owns the source, and a new head brings it forward |
| Temporary forge or Git failure while preparing | Try again in two minutes without a hold |
| Valid approval/proposal superseded before any publication activity | Close the obsolete task; settle and evaluate the new head within the existing budget |
| Published adaptations and a proven equivalent source rebase | Keep proposals awaiting review; no forge writes, new task or budget charge |
| Published adaptations superseded by a new head of the still-open source | Comment on and close those proposals, then retire the task the same way |
| Proposal identity hold and a new source head | If every planned adaptation has a receipt and the forge confirms all of them merged with their recorded identities, complete the old task and consider the new head within the existing budget |
| Exhausted run budget or explicit pause | Hold until explicit human action |

Capacity counts working source-PR tasks per project; it is not a global instance quota or the worker
count. Run budgets count queued evaluations, including superseded ones. A queued first attempt that
a newer head cancels before any lease gives back its run (`queued_run_task_id` on the source names
the task that counted it). Cancellation is conditional on the queued state and commits together with
the task closure and the refunded source, so a concurrent lease wins and keeps the charge, as does a
replacement attempt, which implies an earlier lease. Retries stay counted, since their prompt relies
on the result they follow. Records from older controllers lack the field and are never refunded. Explicit resume renews the
budget and permits a same-head evaluation. Pause cancels queued work; a leased attempt may finish
while further automatic runs stay held. Configuration routing/identity changes require deliberate
handling instead of silently reassigning existing work.

Reopening is detected from the persisted closed flag before replacing the observed state/head.
Resolved-proposal checks inspect durable publication-plan branches on the forge, including proposals
whose creation receipts were lost. A fresh lifecycle retains immutable task/source history and still
applies normal eligibility gates. Same-head reopenings and head changes on continuously open sources
retain their existing budgets and holds, apart from [reevaluation](lifecycle.md#reevaluation). A close/reopen cycle missed between scans requires explicit
resume to renew a held source.

Source closure requires a confirmed forge response; a missing list entry or failed read cannot
cancel a running evaluation. Detection follows the configured discovery poll interval. Cancellation
revokes the lease immediately; the worker observes it on its next heartbeat and stops execution.
Completed results and published adaptations retain their existing reconciliation/inspection rules.

## Frozen input and result handling

The Forgejo adapter supplies the PR-head ref from the configured target remote. The controller fetches
it into its cache and verifies that its SHA equals the API's observed head. A source that changes
during snapshot preparation is read again two minutes later; the agent never chooses a clone URL or publishes to a
source branch. All target/context bases and source input are captured in immutable bundles/policy.

Before preparing any input artifact, a handler with the default `target_conflicts: wait_for_rebase`
checks whether the fetched head merges into the exact target commit that would be frozen.
[`conflicts::conflicting_paths`](../../crates/git/src/conflicts.rs) runs a libgit2 three-way merge
in memory on the bare cache; no worktree, hook or repository code runs. Conflicting paths (bounded
to 20) are stored on the tracking record as `target_conflict` with the head and target commit, a
task-less `discovery.target_conflict` event is recorded, and no task is created, so the run count is
unchanged. No follow-up deadline is set. Later scans compare the recorded head and a fresh
`branch_head` of the target before fetching; while both match, the source keeps waiting without a
fetch or merge; a failed target lookup also keeps it waiting rather than holding it. A new head or
target re-enters the normal path. The merge uses libgit2 defaults without `.gitattributes` merge
drivers, so it can report conflicts that a forge's `merge=union` would resolve. To bound controller
memory, every blob changed on either side since the merge base is first sized from its object
header (submodule commits are skipped); a blob over 16 MiB, or more than one merge base, skips the
probe and the source is evaluated. An unused waiver is dropped when the head moves, and
the UI's **Evaluate anyway** posts the displayed head; it is refused unless the source still waits
for a rebase at exactly that head. The UI shows
**Waiting for rebase** only while the tracking status still carries the conflict reason, because a
later gate on the same head (such as a CI rerun) replaces it. Unrelated histories or a failed
check fall back to evaluation, since the check only saves a model run. Creating a task clears the
record. Resume (**Evaluate anyway** in the UI) waives the check for the recorded head
(`target_conflict_waived_head`) until that evaluation is queued, and feedback bypasses it. Both fields are optional in the JSON tracking record, so older records remain readable.
Equivalence handling of published adaptations is unchanged: a deferred head never had one.

The source can be behind its target. The prompt asks the agent to identify the PR's own changes
from their merge base, then evaluate integration with the recorded target. A two-tip tree diff can
show newer target work as absent from the source; that absence is not a change made by the PR.
Replacement candidates must preserve unrelated target work. Since prompt template 13, the agent is
told not to adapt a source only because it is behind: it adapts when the change needs fixing or
conflicts with the recorded target. This is agent guidance, not an
independent semantic guarantee supplied by the controller.

When the matched handler requests CI results, the adapter's already-fetched complete visible
listing is normalized and frozen in the source policy alongside the exact head: commit statuses and
latest check runs on GitHub, and the latest status of each context on Forgejo, where Actions jobs
report commit statuses. Prompt template 9 renders the overall state and each name/status/conclusion as an
explicitly untrusted point-in-time JSON block. When separately permitted, the controller finds
completed failed jobs at that head, verifies their run attempt and exact job identity, and freezes up
to two sanitized, bounded excerpts as private content-addressed artifacts. The adapter decides which
results are candidates. GitHub uses a single-repository Actions-read token and failed check runs.
Forgejo uses failed commit statuses whose target URL links an Actions job of the same repository
(`…/actions/runs/<run index>/jobs/<position>`). It lists the runs for the exact head, refusing a
listing over one page, finds the run by index and the job by its own URL. The status name must end
in `/ <job> (<event>)`. It reads that attempt's plaintext log and rereads the job afterwards; a
rerun in between discards the log. Statuses from other CI systems are skipped. A failed or unavailable log fetch records an outcome without suppressing task creation.
The worker receives only the selected excerpt in its task document, not the token or signed URL.
The bounded excerpt preserves a strong diagnostic from the final 64 KiB of sanitized output when
cleanup or teardown would otherwise displace it from the final lines.
Python diagnostics retain bounded endings of the last two tracebacks, including their exception
messages, rather than only their opening frames. Sections that overlap are merged and omitted
byte counts remain explicit within the existing excerpt limit.
Historical policies omit these optional fields, and revisions take a fresh snapshot from the newly
inspected source.

The task, initial attempt and updated tracking claim are inserted in one SQLite transaction. Input
artifacts are prepared first. The task uses `pull_request` kind. Default dry-run handlers force `shadow` delivery and clear all
effects. Explicit publish handlers force `merge_request` delivery and freeze the publishing bot. Both
clear tagging authority. Source merge permission is retained only for explicit merge handlers;
the source snapshot also freezes `safe_verdict_action`, defaulting historical tasks to comment-only.
Title-scoped tasks freeze the matched title. The handler-selected or default agent profile is resolved
through the project allowlist and frozen with the task policy. Repository snapshots include
provider/API/bot identity.
The worker job can therefore use the existing version-1 input-ref contract.

In dry-run mode, before recording an accepted result, the controller rechecks source head, state, target, author and
draft status. Title-scoped tasks also require the exact matched title to remain unchanged.
Changed/closed input becomes obsolete history; a later scan can evaluate the latest
eligible head within the same budget. A current `approve_untouched` or `proposal` completes the
assessment without publication. The normal publisher also rejects shadow delivery defensively.

Authentication and CSRF protections apply to UI scan/pause/resume and feedback; admin routes require
the separate admin token. Feedback on the current source task creates a new linked assessment using
current configuration and inputs. Feedback on an older task cannot overwrite a newer evaluation.
The [Incoming changes view](../../crates/server/src/ui/incoming.rs) aggregates stored tracking across
projects. Its GET and polling requests never scan; POST scan chooses a project or all configured
projects, while pause/resume target one source. Structured project/search/status/page fields preserve
the view after an action without accepting a redirect URL. The UI calls `shadow` delivery **Dry run**;
stored contracts and scheduler status comparisons retain their existing values.
The [discovery regression suite](../../crates/orchestrator/tests/support/discovery.rs) exercises these
transitions; the real Forgejo suite verifies its PR-ref behavior.

Publish mode uses [source publication](../../crates/orchestrator/src/source_publish.rs): current
source, target/context and authority checks, durable plans, zero-lease branch creation, owned PR
receipts and COMMENT review deduplication. Incomplete publication is retried after temporary failures
and restarts, and otherwise held for explicit retry.
Adaptation titles name the source PR (`Adapt #3: <first commit subject>`) and are bounded to fit
Forgejo's byte limit after mention sanitizing. Plans recorded by an older release replay their
stored title on retry; proposals already open keep it, and later adaptations use the new form.
Source-head mismatches use a structured error with the frozen and observed commits. An otherwise
eligible valid approval/proposal can be retired automatically only before publication plans/effects
or `assessment.*` events and with no proposal receipts. `publication.retry_requested` alone is not
a remote effect and does not block recovery, including eligible stale holds left by an older release.
A recognized transient execution failure with no result can likewise retire when discovery already
observed a newer head, without retrying its obsolete inputs or overriding explicit source pauses. The persisted follow-up waits for the new head
to settle; its run count is retained, and exhaustion pauses it. Other authority/identity changes,
failed/needs-human results follow [reevaluation](lifecycle.md#reevaluation), and explicit operator pauses retain their holds. CI-wait
reconciliation uses the same guard; discovery leaves that decision to the delivery reconciler.
Unpublished results keep these rules even for equivalent rebases. Equivalence preserves an existing
adaptation delivery; it does not authorize publishing a verdict for a commit the worker did not assess.
A delivery hold for failed checks and a waiting delivery retry also retire on a new head, even after an
approval was published or a merge was planned, because both are bound to the assessed head; see [GitHub internals](github-integration.md#safe-source-actions).
Awaiting proposals suppress new evaluations. When the source head moves, the delivery reconciler and
held-task recovery first try to preserve the existing adaptations. The controller fetches the configured
target branch and forge PR-head ref into that repository's bare cache and checks both against the
fresh forge observations. `same_change` compares the frozen job's target/source pair with the fresh
target/observed-source pair, each against its own single merge base. Exact changed paths, object IDs
and modes must match; absent history, fetch/ref races, errors, empty changes or ambiguous merge bases
fall back to ordinary supersession.

A successful proof records `source.equivalent_head_observed` with task, frozen/observed heads and
frozen/fresh target commits. One observation per task and observed head survives scans and restarts.
This event sits outside `assessment.*` and `publication.*`: it never changes frozen job/policy inputs
or manufactures `assessment.published` for the new head. Proposals stay open at their recorded branch
heads with no comment, close, push, new task or run-budget change. Older stale-head holds can return
to awaiting review. Human merges complete the task normally; discovery reuses the recorded equivalent
head only for published adaptations, including its completed-head listing shortcut. Dry runs and
source-only reviews/approvals still require a fresh assessment after any head change. All source-PR
writes and recovery attribution remain fenced by the exact frozen head. Proposal revisions retain
that same strict check.

When equivalence is not proven, reconciliation closes the task's own proposals with a comment naming the new head
(`merge_request.close_planned`, then `merge_request.superseded`). The controller passes the expected
branch, target and head, and the forge adapter rechecks them before the comment and again before
closing. If a push still lands just before the close, it reopens the proposal and reports an error,
so the task is held. Otherwise it retires the task with
`"cause": "published_adaptation"`; the `assessment.superseded` event, task closure and source
schedule are saved in one transaction. Every recorded proposal must still be open (or closed under that
plan), authored by the bot from the task's branch at the recorded head, and every publication plan
must have a receipt; otherwise, or after an explicit pause, a closed/merged source or a human-closed
or merged proposal, the task is held as before. Resume closes such obsolete proposals too, but retains
equivalent ones, then checks planned branches for open PRs before creating another task; feedback only
checks. Retained open proposals therefore block both replacement routes. Human merges are observed without
source-merge or tag effects. See [GitHub internals](github-integration.md#scoped-publication).

### App sources

Once all intake gates passed and an evaluation is certain, entries of `app_sources` whose
`title_regex` matches the live title are fetched and frozen into the policy as read-only repositories
marked `app_source`. They then travel like the project's repositories: a proposal revision fetches
them again, and the worker checks them out and reports on them. Branch and tags are fetched into
caches of their own (`@app-sources`), so that a forge's tags never enter the caches publication uses;
refs that are gone upstream are pruned.

A failed fetch follows the ordinary preparation path: a temporary failure is tried again, any other
places an intake hold on that source that a new head releases. Nothing is queued and no budget is
used. Delivery requires each frozen app source to equal the configured one, and every app source that
the live title selects to be among the frozen ones.

### Adaptation merges

A handler with `adaptation_action: merge` freezes that choice into the task's source identity, and the
discovery task keeps the project's `merge_adaptation_merge_requests` effect only for such handlers.
[`adaptation_merge.rs`](../../crates/orchestrator/src/adaptation_merge.rs) runs inside source-task
reconciliation after the recorded proposals were compared with the forge. It acts only while the
task awaits review, the source passes the publication freshness check (authority, unpaused, still
the tracked task's, open, same author/branches/frozen title, not a draft, frozen head), has no change
request, and both the frozen policy and the current configuration (handler by ID, project effect,
no drafts) still allow it. A `publication.workflow_authorized` event excludes the task; an automatic
`publication.workflow_auto_authorized` for version-only workflow changes doesn't. Every open
proposal must still be the bot's open PR from its `artidezi/` branch into the configured target at
its receipt head (`ExpectedProposal::matches`), not a draft, with successful checks and no change
request; otherwise nothing merges. The source gates and the gates of every remaining open proposal
are repeated before each merge. Each merge
records `adaptation.merge_planned`, passes the receipt head to the adapter (a merge commit) and
records `merge_request.automerged`; a forge error records `adaptation.merge_failed`. Any plan for an
open proposal's current head, with or without a failure receipt, stops automatic merging for that
task: a lost success is observed as a merged proposal, while a refusal or crash is left to a person.
Revoking the opt-in leaves the task awaiting review instead of holding it. The Forgejo adapter merges
its own proposals only with green checks; the GitHub adapter merges a bot-authored `artidezi/` PR only in
repositories `with_adaptation_merges` lists, built from projects with the effect and an opted-in
publish handler.

After each supersession close or observed adaptation merge, the controller attempts branch cleanup
inline. It confirms the bot-owned proposal is closed or merged, respectively, at the receipt's head,
checks current repository write authority, and refuses cleanup if an open proposal or unresolved publication plan uses the
branch. Only the receipt's exact `artidezi/<task_id>` branch in its frozen forge/repository is eligible.
`merge_request.branch_delete_planned` records that identity and head before a Git deletion through
the bare cache, using publication credentials and an exact-head lease. An absent branch succeeds;
a moved branch is refused without adopting its new head. `merge_request.branch_deleted`,
`merge_request.branch_delete_skipped` or `merge_request.branch_delete_failed` records the outcome.
Cleanup failures are logged and never block task retirement, completed delivery or the next assessment.

Supersession cleanup reuses the close plan and ownership checks.
A crash before its terminal outcome can retry only the original receipt/lease, including when the
delete succeeded but its response was lost. A recorded terminal outcome is never retried, protecting
branches recreated afterward. Merged proposals use the same guards and a bounded durable cleanup
queue, including partial merges in multi-repository tasks; see [proposal cleanup](lifecycle.md#proposal-branch-cleanup).
There is no sweep of historical or human-closed proposal branches. Equivalent rebases retain their
open proposals and branches until merged or superseded.

Source approval/merge uses the additional policy and recovery gates described in
[GitHub internals](github-integration.md#safe-source-actions); they are provider-neutral and also
apply on Forgejo.

The Forgejo adapter adds its own guards. It approves only repositories watched by an approve/merge
handler, and merges another author's PR only when a merge handler watching that repository matches
the author (a login, an anchored pattern or a catch-all) and checks are green; ArtiDezi's own
proposals follow their delivery mode, and also merge only with green checks. The GitHub adapter applies the same per-repository author
limit to merges ([`SourceMergeAuthors`](../../crates/forge/src/lib.rs), built in
[`forges.rs`](../../crates/orchestrator/src/forges.rs)). Approval rereads the PR and posts an `APPROVED` review on the exact head; the receipt
must match bot, commit, body and state. Merge sends `head_commit_id`, so Forgejo answers
`head out of date` instead of merging a moved head; that maps to a head-moved error. While
Forgejo is still recalculating mergeability after a review or status change, the adapter retries
for up to five seconds. A successful response is confirmed by rereading the PR: it must be merged at
the expected head, and its `merge_commit_sha` is the returned commit. Review listings report every
submitted decision, including dismissals; pending drafts and review requests are skipped and unknown
states stop automatic actions. Commit statuses are read across all pages, because Forgejo's combined
state covers only the first page.

Forgejo and Gitea accept a PR whose head the target already contains, typically a reused updater
branch an earlier PR merged, and then refuse its merge with `405 Please try again later`, the same
answer as for pending mergeability. Before planning a source merge, the controller therefore fetches
the current target and the source ref into its Git cache. If the target contains the assessed head,
it records `source.close_planned` (head and target commit), and `close_contained_merge_request`
comments and closes the PR. Before the comment and again before the close, that adapter method
rechecks the exact number, author, branches, open state and head, the merge handler's author
permission, that the target branch is still at the commit the controller checked, and, through
Forgejo's compare API in both directions, that the head adds no commit to it while it adds commits
to the head (Forgejo and Gitea list no commits for unrelated histories). A newer head reports
`HeadMoved`, so the source is reassessed as for any moved source; a moved target is a temporary
error. A push, retargeting or target move that lands between the last check and the close is
reopened, as for proposals. `source.closed` then completes the task and is never followed by another
close. A lost close response is recovered from the planned event and a closed PR at the same head
whose current target still contains it, without another write; otherwise the task stops for a
person. A retry before the close can repeat the comment. GitHub refuses PRs without commits and marks a PR merged
once its target contains its head, so its adapter has no such close; a contained source that is
still open there stops for a person instead of sending a merge.
Issue intake and comment commands remain future work.
