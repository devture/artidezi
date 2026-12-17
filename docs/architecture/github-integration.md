<!--
SPDX-FileCopyrightText: 2026 Slavi Pantaleev
SPDX-License-Identifier: Apache-2.0
-->

# GitHub integration

The [enrollment guide](../user-guide/github-enrollment.md) covers operator setup. GitHub.com intake
uses the existing project/discovery model: ordered author rules with optional title narrowing,
polling, source-head deduplication,
settling, bounded evaluation budgets and explicit holds. No webhook server, issue intake, required
catch-all or general event engine is introduced.

## Authentication and reads

[`GithubForge`](../../crates/forge/src/github/app.rs) implements reads and explicitly scoped publication in `ForgeAdapter`.
One binding has an App client ID, installation ID/account, bot login and PEM secret reference.
Configured project repositories form its allowlist. The controller signs RS256 JWTs using OpenSSL,
checks App/client/bot and installation identity, requires the requested permissions, and issues a token for
one configured repository at a time. Both selected-repository and all-repository installations are
accepted; neither automatically enrolls projects. Returned scope and expiry must match expectations.
Tokens are cached with a two-minute renewal margin; renewed tokens recheck installation identity.
A rejected repository token clears cached credentials so a later request can authenticate again.
Keys, JWTs and tokens never enter policy snapshots, worker jobs or result records.

The fixed-origin [HTTP layer](../../crates/forge/src/github/http.rs) permits GETs, installation-token
issuance and typed publication POST/PATCH/PUT operations. Mutations are never automatically retried. It refuses redirects, bounds responses to 8 MiB, suppresses response/error
body contents and supports bounded ETag caching. Expired or failed requests cannot return cached
success. Server retry/reset deadlines are honored in memory and persisted in SQLite
by discovery/result processing; forced scans still respect that backoff after restart.
[Improvement reporting](improvements.md#reporting-is-its-own-delivery) uses a second lane with
its own backoff and token cache: its rate limits and refusals never delay pull request work, while
it waits for the shared backoff. Its requests also end by the reporting pass's deadline. Poll timing
is persisted before contacting the forge. Repository-wide scan errors wait for the configured
poll interval; failed direct follow-up reads retry on the bounded follow-up cadence.
Preparation/result failures retain their explicit hold behavior.

The adapter resolves target branches, lists sources and reads exact-head statuses/check runs.
Check runs whose GitHub Actions suite came from `workflow_dispatch`, `schedule` or
`repository_dispatch` are dropped before the checks summary, matching GitHub's pull request rollup:
those events cannot come from the change under review. The workflow event comes from a complete
Actions-read listing for the exact head; an incomplete listing is an error, and an installation
without Actions read keeps every check run.
`refs/pull/N/head` is fetched from the configured target repository, including fork contributions;
API-provided clone URLs and fork destinations are never followed. The controller verifies the
fetched PR head and target branch against their reported commits before building bundles.
Credential callbacks accept only the original Git URL; Git HTTP redirects are disabled.

The visible CI summary is conservative but is not required-check/branch-protection verification.
An empty check set is distinct from pending; all-skipped/neutral checks are terminal but cannot
authorize automatic source action. An empty set authorizes it only under a handler's explicit
`safe_verdict_checks: passing_or_none`. Running or unknown checks keep the summary pending even when
another check has already failed. The read-only
inspector uses the same checks parser. API file patches are optional/incomplete and never substitute
for the Git bundles used by the worker.
For an opted-in incoming-change handler, the adapter also retains the complete visible status/check-
run names and states from that same read and freezes them into agent context. A separate project
permit and handler opt-in can also collect bounded failed Actions job excerpts with an Actions-read
token restricted to one configured repository. The adapter checks the source SHA, run attempt and job
identity through Actions APIs; it never follows check-run details URLs. It sends the bearer only to
the GitHub API, then downloads the short-lived signed log redirect without that credential. A missing
or rejected optional log keeps an explicit unavailable outcome. All CI context is untrusted,
point-in-time evidence and never weakens the fresh publication gate.

## Scoped publication

Each handler defaults to `mode: dry_run`. An optional title regex narrows an author list or pattern;
it never replaces repository or author authority. A `publish` handler also requires the project publication
effect; tasks freeze this choice. Dry runs clear all effects and tagging. Publish tasks permit
COMMENT reviews and human-reviewed adaptation PRs by default, with an explicit source-action
policy for approval/merge and a separate `adaptation_action: merge` opt-in for adaptation PRs. Tagging is always cleared; the merge effect is retained only for merge handlers. Historical dry-run tasks cannot be promoted.

The GitHub binding derives its writable repository set only from explicitly enabled publication
projects, excluding read-only context. Read tokens always request exactly five read permissions,
or Metadata and Contents alone for repositories that are only app sources, which get no other token;
publication uses a separate token cache with Contents and Pull requests write. Returned token scope
must exactly match the request even if installation permissions are broader. Separate repository sets
grant approval and merge capabilities, derived only from opted-in source handlers. One-off manual tasks
are allowed for configured projects, while publication, tags and branch deletion remain controlled by
explicit project effects. The Git push boundary asks for scoped
publication credentials; worker documents contain none of them.
Superseded and merged proposal branch cleanup uses those same single-repository publication
credentials and Git's exact-head lease on both GitHub and Forgejo. The GitHub publication token already requires
Contents write; cleanup adds no App permission and does not use an unconditional REST ref deletion.

An explicitly authorized source proposal that changes `.github/workflows` uses a third token cache.
That token adds Workflows write for one configured repository only; ordinary publication tokens never
include it. The App installation must independently grant Workflows write. No project or handler
setting grants workflow publication to future tasks.

[Improvement issues](improvements.md#authority) use a fourth token cache with only Issues write and
Metadata read for one repository. Its repository set is derived only from projects with an
`improvements` block and a `publish` assessing handler: their `read_write` repositories plus their
`report_repositories`, so it can include a `read_only` repository that publication tokens never
reach. The adapter refuses issue writes outside that set, comments on and closes only issues the
App opened, and checks that a created issue carries its label, because GitHub drops labels a token
may not set without an error; GitHub creates a missing label with the issue. Issue reads use the
observation token. A deleted or transferred issue reads as gone, a refused read as inaccessible.
GitHub also answers 404 or 410 for existing issues when the repository's issues are disabled or not
readable, so a missing issue reads as gone only when an issue listing of the repository succeeds.
Issue and issue-comment listings of more than one page request every page again, with
`If-None-Match`, after the last page and start over when one changed, since GitHub pages by offset
and a closed issue would otherwise hide another; after three changed reads they fail as temporary.
Pages are compared by ETag (kept on a 304), not by the entries they list, so an issue that closes
and reopens during the read still counts as a change: its `updated_at`, and so the ETag, moved.

[`source_publish.rs`](../../crates/orchestrator/src/source_publish.rs) verifies frozen and current
repository identity (provider/API URL/bot/remote/branch), allowed paths, access, handler ownership,
source eligibility/head and target/context bases before effects. Workflow modifications in any
proposed GitHub commit withhold the whole publication before its first push unless an authenticated
admin recorded `publication.workflow_authorized` for the exact validated attempt-record digest.
The grant event records the actor, reason, source head and affected repositories before retry. A
new attempt cannot inherit it. The same gate (`workflow_publication_permitted`, for source, manual
and fix proposals) instead records `publication.workflow_auto_authorized`, with the files and
references, when [`workflow_versions.rs`](../../crates/orchestrator/src/workflow_versions.rs)
classifies every commit's change of every workflow file as version-only: an edited regular file
with the same line count, whose changed lines differ only in an image reference's tag or digest
(`image:`, `container:` or a step's `uses: docker://…`), and whose YAML differs only at the
matching places (`jobs.*.steps[*].uses` for `docker://`, `jobs.*.container[.image]`,
`jobs.*.services.*.image`). Actions and reusable workflows always stay for a person: a forge
resolves their ref through the action's repository, where a branch can look like a version tag and
a fork's commits resolve through the upstream name, while a registry tag or digest resolves only
inside that image repository.
Either check refusing records `publication.workflow_review_required` with the changed files, once
per attempt record, and holds the task. While no grant follows it, the task page shows those files'
sections of the attempt's collected diff, which libgit2 parses so that quoted or escaped paths match
the recorded ones. It offers its form only when every recorded file has a text section it shows in
full; otherwise it shows a warning and leaves authorization to the admin API. The form calls `authorize_workflow_publication` with
the attempt ID and record digest the page rendered, so a newer attempt refuses a stale form. Retry still uses the original validation, fresh scope/freshness gates,
durable plan and proposal receipts; a failed or lost response never authorizes a second candidate.
These checks bound
authority; they do not prove semantic correctness of agent reasoning or patches.

A `publication.planned` event stores the recreated commit, local ref, branch, title and body before
Git push. Initial push requires an absent branch through a zero-OID lease; recovery accepts only the
planned head. All-state proposal lookup distinguishes a lost response from absent, closed, edited
or foreign publication. Owned review markers plus exact body and source SHA recover COMMENT reviews
without duplication. This is reconciliation, not an atomic transaction with the forge. External
changes can still race the last check and effect; later checks hold the task, without deleting effects.

Errors pause the source. A restart finds working publication tasks whose results are already valid
and holds them for explicit retry. Retry loads the original validated artifacts and durable plans;
it never reruns the model. Current scope/freshness gates still apply. Pending plans depend on their
recreated Git objects: retain caches alongside durable state until publication resolves. Missing
objects fail safely. Fresh evaluation/resume checks all planned branches for open proposals,
including lost receipts. It cannot create replacement tasks while those proposals remain open.

After delivery, reconciliation observes human merges of the recorded proposal heads, merges them
itself only under an opted-in adaptation merge (below), and attempts
leased cleanup of their branches. Cleanup is independent of delivery success and can retry after
the task becomes done; see [proposal cleanup](lifecycle.md#proposal-branch-cleanup). A moved source
can also close owned obsolete proposals and attempt leased cleanup of their recorded branches;
[supersession](pr-discovery.md) describes the ownership, recovery and nonblocking failure rules.
Changed proposals require attention. Source approval/merge is a separate path; there is no automatic source
closure for replacement proposals or direct release operation.

## Verification

The test-only loopback fixture uses disposable RSA keys and verifies JWT signatures/claims. It
checks installation identity, scope, renewal/revocation, conditional requests, permission errors,
backoff and refused redirects. Fixture support is compiled only for tests or the explicit
`test-fixtures` feature, never enabled by YAML or ordinary release builds.

The full controller test combines that App HTTP adapter with disposable local Git transport and
the scripted worker: source discovery, frozen fork input, context repository, candidate patch,
verification, local result recording, restart deduplication and pause/resume. It asserts zero
repository writes and that credentials stay out of worker documents. Separate cases cover pending
CI, moved source heads, persisted backoff and old queued publication after a forge becomes read-only.
Publication cases exercise one COMMENT, adaptation delivery, lost PR/review responses, restart
recovery, forbidden workflows, moved context and authority changes. Multi-repository tests observe
human merges without release effects. Forgejo tests exercise real Git authentication, COMMENT,
change-request and APPROVED review receipts, and source approval and merge of another user's PR.

Source review bodies keep concise verdict/risk/question context visible and place the complete
agent evidence list in a collapsed disclosure. Evidence-note formatting preserves inline code,
identifiers and HTTP(S) Markdown links, breaks links to anything else (inline or by reference
definition, checked again with a Markdown parser on the sanitized text), escapes raw HTML and neutralizes mentions and anything
that looks like one of ArtiDezi's `<!-- artidezi:… -->` markers, which recovery relies on. This presentation
does not promote agent prose into verified controller evidence.

Local fixtures prove these contracts, not a particular live App's registration or worker tooling.
Run `github-check`, verify the real installation and review pilot outcomes before widening access.
It also issues an issue-write token for each repository in the improvement issue set.

## Safe source actions

The source snapshot freezes `safe_verdict_action` (`comment` by default, omitted on serialization
for historical snapshot-digest stability). Title-scoped tasks also freeze the selected title and
require it to remain exact through delivery. Approval/merge rechecks that current policy still grants
that action. Accepted unchanged results qualify when the configured source checks and review gates
pass. The controller requires fresh green forge checks regardless of intake gating, and rejects
outstanding change-request reviews. The snapshot also freezes `safe_verdict_checks` (`passing` by
default, omitted on serialization). Under `passing_or_none` a head with no reported checks at all
qualifies too; the approval body says so and the `assessment.approval_planned` and
`source.merge_planned` events record `"forge_checks": "none"`. Pending, failed and all-skipped
checks are treated as before. The adapters enforce the same rule independently: a separate
`SourceActionsWithoutChecks` grant, derived only from opted-in handlers and scoped per repository
and author, lets them approve (or, for merge handlers, merge) a source with no checks. Worker risk ratings, evidence and questions are retained as
audit context; they are not a second independent veto over the configured action.

An `assessment.approval_planned` event precedes APPROVE. Retry accepts only reviews matching bot,
commit, body and APPROVED state; edited or dismissed approvals are not recreated. The
expected body is the planned one, so checks that appear after a check-less approval do not make it
look foreign.
A review without a receipt is posted again only if it was never confirmed by
`assessment.published` and neither its marker nor another unmarked review of the bot at that commit
exists; otherwise retry stops for inspection. This covers approvals and COMMENT reviews (`assessment.comment_planned`). If the first one surfaces late, two identical approvals
count as one. A
`source.merge_planned` event precedes the merge API call, which includes the expected head SHA.
A successful response records `source.merge_accepted`. A matching merged source plus the exact owned
approval records `source.merge_observed` and completes without another write. This also handles
another actor merging immediately after approval and lost approval/merge responses. Observing the
merge does not assert the actor when the receipt was lost. A lost response of a merge that did not
happen leads to another call at the same expected head. A source whose head the target already
contains is closed instead of merged where the adapter supports it, and stops for a person on
GitHub; see [Forgejo source actions](pr-discovery.md). Paused/superseded tasks cannot recover
or publish without the existing explicit retry path.

The merge endpoint has no expected-base parameter; APPROVE has no atomic expected-head condition.
Read/effect races remain, so repository required checks, up-to-date rules and stale-review dismissal
must enforce the operator's final policy. Do not grant the App bypass permission. Missing CI stays
pending, errors never become green checks, and an empty check set qualifies only under the opt-in
above. ArtiDezi neither changes protection nor falls back to
another merge method. Failed gates hold the task for inspection/retry; temporary failures schedule a
[delivery retry](lifecycle.md#delivery-retries). Pending checks on an otherwise
eligible unchanged result use a distinct `waiting_for_ci` state. Failed checks hold the task too,
but that hold is rechecked (below).

[CI continuation](../../crates/orchestrator/src/source_ci.rs) stores the waiting transition and a
next-check deadline atomically in SQLite (`source_ci_waits`). Maintenance reserves the next deadline
before forge reads, on a fixed 2-minute cadence. Repeated pending checks
do not add duplicate activity events. Waiting occupies no worker or active-evaluation slot; discovery
does not create another task for that source. Removed projects/rules are still checked and held.
Preflight repeats authority, source/context freshness and review checks. Forge backoff and temporary
read failures keep the task waiting; other failures require attention. A known successful CI preflight changes the
task to `working` before effectful delivery, which repeats the existing gates and reconciles exact
receipts. If checks become pending again, delivery can return to waiting. Lost write responses and
crashes after entering `working` become delivery retries. Human pause/close, fresh
evaluation or any other departure from waiting deletes the scheduled check.

The source-action gate reports failed checks as a distinct error. It runs before an approval is
planned, again after it is published, and on every retry. The controller records a `failed_checks`
[hold](lifecycle.md#holds), released by green checks or a new head, and enters `needs_human`.
Maintenance rechecks it on the same cadence while it is the source's current hold; a later hold or
pause replaces it. If the frozen head's checks are green, it records
`delivery.checks_recovered` and runs the ordinary publication retry, which repeats every gate and
reuses an exact existing approval. If the head moved and no reviewer's latest decision requests
changes, it closes the task through the superseded-result path (`assessment.superseded` with `"cause": "failed_checks"`) so discovery assesses the new head
after settling within the retained budget. Red, pending or absent checks and closed sources keep
the hold; forge read errors retry later; other errors convert it into an ordinary hold.

Local HTTP/worker tests cover explicit approval versus merge, controller safety gates and advisory
risk/evidence context, CI pending/failing, review objections, moved source/target, authority revocation, API head races,
protection rejection, lost receipts, external automerge and adaptation PRs retaining human review.
CI-wait tests cover due-time persistence, no duplicate evaluations/effects, approval followed by new
pending checks, cancellation, policy revocation and unchanged worker artifacts across restarts.
Independent verification and direct release automation remain future work.

