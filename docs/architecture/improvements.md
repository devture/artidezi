<!--
SPDX-FileCopyrightText: 2026 Slavi Pantaleev

SPDX-License-Identifier: Apache-2.0
-->

# Improvement issues and fix PRs

Using it is described in the [user guide](../user-guide/improvements.md). The main code is in
[`improvement_issues.rs`](../../crates/orchestrator/src/improvement_issues.rs) (reporting),
[`improvement_fixes.rs`](../../crates/orchestrator/src/improvement_fixes.rs) (the delivery gate and
admission of fix tasks), [`fix_tasks.rs`](../../crates/orchestrator/src/fix_tasks.rs) (fix PRs),
[`instance_guard.rs`](../../crates/orchestrator/src/instance_guard.rs) and
[`improvement_view.rs`](../../crates/orchestrator/src/improvement_view.rs) (each row's standing).

## Goal

An assessment of an incoming change often notices debt that does not make the change unsafe: a
setting the new release ignores, a deprecated API that still works, a comment that is now wrong.
Today that debt survives only as prose in the review, and nobody reads reviews once
[digests](attention.md) replace forge notifications.

With this feature the assessing agent proposes such debt as structured findings next to its verdict.
The controller records them as forge issues with one fixed label, and later fixes each issue in a
task of its own, which opens a PR that closes the issue. Forge issues are the record; ArtiDezi keeps
no separate debt tracker, only what it needs to link, deduplicate and schedule its own issues.

The verdict is independent of this. A safe update is still approved or merged, so security fixes do
not wait for cleanup, and nothing about improvements can hold, delay or invalidate the verdict's
delivery. An adaptation remains the exception, for debt that makes the update unsafe as-is.

## Configuration

Off unless a project configures it. Harmless settings have defaults; volume and risk are explicit:

```yaml
improvements:
  level: important          # required: important | thorough
  max_open_fix_prs: 3       # required: fix tasks and fix PRs open at once (1 to 20)
  max_issues_per_review: 20 # optional runaway guard, default 20, at most 50
  label: artidezi-improvement      # optional, default shown
  report_repositories: [auth-module]  # optional read_only repositories that may receive issues
  instructions: >-          # optional, trusted, added to the level's prompt
    Skip cosmetic changes in vendored files.
```

- `important` asks only for debt in what the assessed change touches or makes worse, and for use,
  anywhere in the target, of what upstream has deprecated or will remove, also in
  security-relevant configuration. Other pre-existing bugs are left out, and so are existing
  limitations, such as an unsupported platform, that the change only detects earlier or leaves
  undocumented, and security weaknesses, such as an insecure default or example, that the change
  neither touches nor makes worse, unless they are such a deprecation or removal. `thorough` adds those pre-existing bugs and debt the change does
  not touch, and smaller cleanups such as stale comments and settings without effect. Each level is a fixed prompt section; `instructions` add to it, as project
  `agent_instructions` do, and cannot widen authority.
- At every level, debt is judged by released, stable software: the prompts leave out what only a
  pre-release changes and keep fixes from moving to one. Both make an exception for a dependency the
  project already uses a pre-release of and for projects whose instructions ask for pre-releases, and
  assessments also for one the assessed change moves to a pre-release. These too are
  instructions to the agent, not checks.
- The block applies to every `assess` handler of the project. A handler in `dry_run` records
  proposed issues on the task only. A `publish` handler opens them and lets fix tasks publish.
- Issues are opened in the project's `read_write` repositories, where the fix can land too. A
  `read_only` repository receives issues only when `report_repositories` lists it; those issues are
  never fixed by ArtiDezi (**Report only**). Debt in a repository the project does not configure
  is shown on the task page and in the review only, never reported on the forge. Debt in a
  dependency's own code, configuration or defaults belongs to the dependency's repository, also when
  the assessed change updates that dependency; misuse of a dependency stays the using repository's
  debt. The fix prompt forbids patching or forking a dependency; this is an instruction to the agent,
  not a check the controller enforces.

Validation rejects `report_repositories` that are not `read_only` repositories of the project, a
repository that may receive issues on a forge whose adapter cannot write issues, a label with a
comma (forge label filters split on commas), and the block on a project without `assess` handlers.

Fix PRs need the project effect `publish_adaptation_merge_requests`, so a project that opened
issues in its `read_write` repositories without it would never start their fixes. That cannot be
configured: every `publish` handler already requires the effect, and only a `publish` handler opens
issues. Issues without fixes are what `report_repositories` are for: the design has no report-only
mode for `read_write` repositories, so validation needs no rule of its own for it.

### Authority

The block is the opt-in for both new kinds of forge write, and grants nothing beyond them:

- **Issue writes** (create, comment, close, and creating the label) form a capability of their own,
  derived from current configuration only: per forge, the set of repositories that a project with
  improvements and at least one `publish` assessing handler may write issues to (its `read_write` repositories
  plus its `report_repositories`). Adapters refuse issue writes outside that set, like the existing
  approval and merge sets. On GitHub they use a separate single-repository token with Issues write
  and Metadata read only; ordinary publication tokens stay unchanged and never reach `read_only`
  repositories. `github-check` verifies `Issues: write` for those repositories.
- **Fix PRs** use ordinary publication of the project's `read_write` repositories with the
  `merge_request` delivery mode; fix tasks clear every merge, approval and tag effect. The cleanup
  of a fix PR's branch after its merge, or after ArtiDezi closed it, is authorized by the same
  current-configuration checks as the fix's publication (the project still has improvements with a
  `publish` assessing handler for the repository and permits `publish_adaptation_merge_requests`,
  and the repository and forge are the frozen ones), on GitHub too. It does not need the
  manual-task GitHub effect, which fix tasks clear and which keeps gating manual tasks.

Every issue write, including each retry, repeats these checks immediately before the request: the
current configuration still grants issue writes for that repository, at least one of the project's
handlers is still `publish`, and the frozen forge, API base URL, bot login and remote equal the
current ones. A failed check records `improvement.write_refused` and drops that write without a
retry; it is shown on the task and the Improvements page. A forge that now points at another
instance (provider, API base URL or bot login) is the exception: the row waits for its instance
instead, as [below](#rows-of-another-forge-instance). Existing tasks keep their frozen policy,
but frozen policy never authorizes a write that current configuration no longer allows.

## Assessment

### Job and prompt

Jobs of an assessing handler with improvements carry a new `improvements` section (job schema
version 5, version 6 with closed issues): the level, the trusted instructions, the runaway limit,
the repositories that may receive issues, and a frozen snapshot of the label's issues in those
repositories: the open ones, and those closed in the last 180 days without a fix. The prompt
template adds the level's section and renders the snapshot as untrusted forge data, like
[CI context](pr-discovery.md#frozen-input-and-result-handling).

The snapshot is bounded: at most 100 open issues per repository, newest first, and at most 50
closed ones (`closed`), newest closed first, each with number, title, author, whether ArtiDezi
opened it, the first 2 KiB of its body and, for closed ones, `closed_at`. Open issues fill at most
64 KiB; closed ones fill the rest of 96 KiB in total. Repositories take turns within each, and the
omitted counts (`omitted`, `closed_omitted`) are stated. A closed issue is left out when ArtiDezi
fixed it: its row records a merged fix PR on the same instance. The cached listing already leaves
those out, and preparation filters again with the rows as they are then, for a fix recorded after
the listing.

Task preparation sends no forge request for it: preparation runs inside the serialized controller
operation, and a slow issue forge must not keep a verdict waiting there. The
[reporting job](#reporting-is-its-own-delivery) instead keeps a cached labelled-issue listing per
repository that may receive issues, for every project with improvements, stored in SQLite with the
time it was taken (`improvement_issue_snapshots`) and already bounded per repository as above. A
listing reads the label's open issues, then its closed ones updated in the last 180 days (closing
updates an issue, so this is a superset) and keeps those closed since then; it is complete only
when both reads succeeded. Each
listing records the forge instance it was taken from (provider and API base URL) and the bot login
that ownership was judged for: an issue number and ArtiDezi's ownership mean nothing on another
instance. Each pass lists a repository again, last in the pass, when the job opened or closed an
issue there since, and otherwise at most every five minutes; a listing waiting for a known backoff
is skipped. A listing whose instance or bot login is not the forge's configured one is dropped and
taken again in the same pass. A failed listing keeps the last complete one, with the instance it
was taken from, and records why. Preparation freezes the cached listings into the job when every
one exists, was complete, is at most an hour old and was taken from the instance and bot login the
task's repository was resolved against. Forges page these listings by offset, so an issue that closes on an earlier page while
later ones are read would hide another, even if it reopens before the read ends: a listing of more
than one page requests every page again after the last one, the last included (conditionally on
GitHub, where an unchanged page costs no rate limit), and starts over when one changed, at most
three times, then fails as temporary rather than return an incomplete listing. A page counts as
changed when any of its issues did, not only when it lists different ones: on GitHub its ETag
differs, on Forgejo an issue's number or update time, which a close and a reopen both move. The same applies to every issue and issue-comment listing of this feature. If a repository's
listing is missing, has never completed, is older than an hour or belongs to another instance or
bot login, the job is prepared without the
`improvements` section, the agent is not offered findings, and the task page says why ("Not offered:
the issue listing of app is out of date", with the last failure when there is one). The assessment
itself is never delayed for it.

The prompt asks the agent to:

- report only debt it verified in the assessed target and change, not speculation;
- group related findings into one issue and keep unrelated ones apart, since each issue becomes one
  PR;
- name stable anchors (a file plus the setting, function, class or heading) rather than line numbers;
- say "already covered by #N" for an open issue instead of proposing a duplicate, optionally with
  new evidence;
- not report debt again that a closed issue describes, since a person decided against it (or it
  ended otherwise), and write nothing for it; only with materially new evidence since it closed
  (it now fails, an announced removal came close, a security impact appeared, the change made it
  worse) report it as a `new` entry with `reraises` naming the closed issue and `new_evidence`
  saying what is new;
- keep the verdict independent: debt alone does not justify an adaptation or `needs_human`.

### Findings document

Findings never travel in `result.json`. A job that offers improvements names a second output path
(`ARTIDEZI_IMPROVEMENTS_PATH`) for `improvements.json`, which the agent always writes (an empty list
when it found nothing), with its own schema and a 256 KiB limit. The
result contract is unchanged, so the result is read, size-checked and validated exactly as without
the feature. The findings document is optional in transport too: it is not one of the attempt's
artifacts and is not listed in the attempt record, so the existing upload and integrity checks never
see it. Before its ordinary uploads, the supervisor offers it in a separate best-effort request
(`/worker/v1/attempts/{id}/improvements`) under the same lease, a single try with a 30-second
overall timeout (the document is at most 256 KiB); whatever happens, it then uploads the artifacts
and submits the record as without the feature, so the verdict waits at most those 30 seconds. The
controller stores the document under its hash, bound to the attempt (`improvement_findings`, state
`received`), and ingestion ignores it. Only the first offer is kept: offers are handled one at a
time from the check for an existing document through the stored row, so concurrent offers with
different bodies cannot each store a document; repeating the kept document succeeds again.

The transaction that accepts the attempt's result marks that row `pending`, or records a row
`missing` when nothing arrived. A separate maintenance step, which survives restarts because it works
only from these rows, decodes and validates each `pending` document and then, in one transaction,
inserts its finding rows (unique per finding ID, so a repeated run inserts nothing twice) and marks
the document `processed` or `rejected` with the reason. `missing` and `rejected` record a findings
diagnostic on the task (**Fix needs attention**); the verdict is never affected. A document whose attempt's result
was rejected stays `received` and is never processed. The document holds a `schema_version` (1)
and an `improvements` list; each entry is one of:

```json
{"kind": "new", "repository": "app", "title": "…", "what": "…", "why": "…",
 "where": [{"path": "settings.php", "anchor": "$legacyOption", "line": 57}],
 "suggested_fix": "…", "evidence": [ … ], "reraises": 4, "new_evidence": "…"}
{"kind": "covered", "repository": "app", "issue": 9, "new_evidence": "…"}
```

`line` is optional and refers to the assessed commit. `evidence` uses the existing evidence type,
at most five entries. Field lengths are capped (title 120 characters, `what`/`why`/`suggested_fix`
4 KiB each, 1 to 20 anchors with relative paths); `new_evidence` is optional for `covered`, and a
`new` entry has it exactly when it has `reraises`.

The findings are checked on their own, after the verdict was accepted: valid JSON within the
limit and schema, at most
the runaway limit, only repositories that may receive issues, `covered` only for open issues in
the snapshot, `reraises` only for closed snapshot issues of the entry's repository, and only with the outcomes `approve_untouched` and `proposal` (findings with other
outcomes are ignored and noted: the document becomes `ignored`). A document that fails is
dropped as a whole and recorded as `improvement.findings_rejected` with the reason, shown on the
task page and as a **Fix needs attention** item; the verdict is unaffected. A `covered` entry may
name any snapshot issue, also one a person opened, but ArtiDezi comments only on its own issues; a
reference to someone else's issue is recorded on the task and writes nothing.

Each accepted entry gets an immutable finding ID, `<attempt id>:<index>`. Revisions and reruns of a
task produce new attempts and therefore new IDs, so a marker never names two different findings.

## Opening issues

The controller renders every issue body itself from the structured fields, with the same
sanitizing as reviews (mentions neutralized, raw HTML escaped, links limited to HTTP(S) whether
inline or by reference definition, with angle-delimited destinations unwrapped before escaping so
the check sees what Markdown links to; a Markdown parser then reads each sanitized field, and if it
finds a link, image or reference definition whose destination is not HTTP(S), every link of that
field is broken, falling back to code should one still form; and every
HTML comment starting like `<!-- artidezi:` in a field broken with a zero-width space, so no field
can carry a marker):

- a first line naming the change it was found on and its assessed commit, and saying the change was
  not held back;
- for an entry with `reraises`: "Previously reported in #N, closed <date>. What is new since:" and
  its `new_evidence`;
- **What**, **Why it matters**, **Where** (each anchor in code style, linked to its line or file at
  the assessed commit, under "as of `<commit>`"), **Suggested fix**. The assessed commits come from
  the attempt's immutable job, since a revision resolves fresh bases into its job without changing
  the task;
- the evidence in a collapsed `<details>` block, as in reviews;
- "ArtiDezi will open a PR that fixes this issue once #N lands. Close the issue to skip it." (for
  report-only issues: "ArtiDezi does not change this repository.");
- a marker `<!-- artidezi:improvement:<finding id> -->` on its own last line.

### Reporting is its own delivery

Processing a findings document inserts one `improvement_issues` row per finding, state `pending`.
These rows are processed by their own
reporting step, not by the task's delivery: they never change the task's state, gates or holds,
and the task completes, waits or is held exactly as without the feature.

The step is a periodic job of its own
([`ImprovementReporter`](../../crates/orchestrator/src/improvement_issues.rs)), run at the
maintenance interval beside the maintenance pass and, like [digests](attention.md#digest-implementation),
outside the serialized controller operation: while it waits for a slow issue forge, worker
results are still ingested and verdicts delivered. It reaches the database through the state
handle with short transactions, and the forges through their improvement lanes (below) without
the controller's lock. Passes never overlap: one runs at a time and the next starts after it.
Pausing automatic work pauses reporting too: a pass checks for a pause before recording a write's
plan, and the improvement lanes check it immediately before each HTTP request they send, also the
reads and token renewals inside one adapter call (an ownership read before a comment or close,
Forgejo's label lookup before an issue), so no write follows a pause even after a slow read. A
request refused by a pause sends nothing. A pass stopped by a pause ends like one cut short by its
deadline (below): the row stays as it was, without counting as a retry, and a plan recorded for
a write that a pause refused is resolved by its marker like any other.
Before acting on a row, the step reads it again and changes it only from the state it was read in,
so a change made meanwhile by maintenance, such as its task retiring, wins. Later steps that send
forge requests for these rows (fix scheduling, confirming issues before fix effects, issue
reconciliation) belong to the same job and
follow the same rules.

A pass is bounded: at most 8 rows, and a deadline of five minutes. No request starts after the
deadline, every request's timeout is shortened to what is left of it, and paged listings check it
between pages. A row cut short by the deadline stays as it was and continues in the next pass,
without counting as a retry; a write whose response was lost is found by its marker, as below.
The rest waits for the next pass, oldest first. Every request of the step, issue requests and the
pull request reads of its delivery check below alike, also has a backoff of its own. On GitHub the
adapter hands the step a client on a separate HTTP lane with its own token cache, so even token
renewals go through it: a rate limit or refusal there sets only that lane's backoff, stored beside
the forge's own (as `<forge>#issues`), and the requests for pull requests and verdicts never wait
for it. The lane does wait for the forge's own backoff, so it never spends a rate limit that a
delivery waits for. The cached issue listings for task preparation use the same lane. Forgejo and Gitea
keep no backoff.

A pending row becomes due once its assessment delivered its verdict: `assessment.published`,
`source.merge_accepted` or `source.merge_observed` of the row's attempt, or a recorded receipt for
every adaptation proposal that attempt planned. It needs neither an open source nor an unchanged head after that point: the debt was
found in what the assessment saw. A task retired before any delivery (superseded, closed, or held
until a person closes it) drops its pending rows as `superseded`; the next assessment reports them
again, and the snapshot deduplicates. A retired task may still have delivered without a receipt,
for example when a review was posted just before a crash and the source closed before the delivery
retry. So when its attempt planned a delivery, the step first checks the forge with read-only
requests, as delivery recovery does: a review by the publisher at the assessed head with the planned
body and the task's marker, a merge of the assessed head, or every planned adaptation found by its
branch as planned, in any state. What it finds is recorded as `improvement.delivery_observed`,
which counts as delivery. A failed read, temporary or not (a deleted repository, lost access),
leaves the rows pending on the [delivery retry](lifecycle.md#delivery-retries) schedule, counted
per row together with their write retries (`improvement.retry_scheduled`), so the check is not
repeated on every pass; once the retries are used, the rows are superseded with the reason that the
delivery could not be confirmed (`improvement.superseded` with `delivery: unconfirmed`). These reads
use the step's lane like its issue requests; pull requests are read without their checks.
Dry-run tasks record their rows as `would_open` and are never
due.

Each pass goes through the attempts with pending rows by their oldest row and decides once per
attempt whether its verdict was delivered. An attempt still waiting for it is skipped without
taking any of the pass's rows, so held assessments never keep later assessments' findings waiting.

A `new` row whose title equals that of a closed issue of its repository in the frozen snapshot
becomes `closed_title` (`improvement.closed_title`, naming the issue) without a forge request,
unless its entry raises that very issue again with `reraises`. A person decided against that debt;
the agent was asked to raise it again only with new evidence.

For each other due row, after the [authority checks](#authority):

1. The controller rereads the label's open issues in that repository and records the row as
   `duplicate_title` when an open issue has exactly the same title. The row does not adopt that
   issue; the event names it.
2. It records `improvement.issue_planned` with the finding ID, repository, title and a digest of the
   rendered body, then creates the issue with the label (the label of current configuration).
3. It records `improvement.issue_opened` with number and URL, and the row becomes `open`.

A retry after an interrupted request first looks for an issue by the bot carrying the finding's
marker in any state, updated since the plan. Only a marker on the body's own last line counts; a
marker anywhere else is never ArtiDezi's. An issue counts as this row's only when its author,
marker and title equal the plan; a marker found on a different title stops the row as `conflict`
(`improvement.issue_conflict`) for a person.
Temporary forge failures retry on the [delivery retry](lifecycle.md#delivery-retries) schedule,
counted per row (`improvement.retry_scheduled`; waiting for a known forge backoff is not counted).
Permanent failures, and temporary ones once the retries are used, record `improvement.issue_failed`
and give a **Fix needs attention** item. A `covered` entry with new evidence on an ArtiDezi issue
posts one comment with its own plan (`improvement.comment_planned`), receipt
(`improvement.comment_posted`), marker and the same recovery; a bot comment ending with the marker is
the receipt. Whether the issue is ArtiDezi's comes from the frozen snapshot (opened by the bot and
carrying a marker), and the adapter refuses comments on other issues anyway. A `covered` entry
without new evidence, or naming someone else's issue, becomes `covered` without a write
(`improvement.covered`).

The label must exist or be creatable: Forgejo and Gitea need its ID, so the adapter looks it up and
creates it if missing; GitHub creates it with the issue.

### Rows of another forge instance

A row's issue number and ArtiDezi's ownership mean something
only on the forge instance (provider, API base URL and bot login) its assessment was resolved
against. API base URLs compare in a canonical form, wherever instances are compared (cached
listings, issue reads, confirmations, rows and their writes): scheme and host lowercased, the
port compared as a number, the default port (443 for `https`, 80 for `http`) and a trailing slash
dropped, the path's case kept. So `https://Forge.example.org:443/api/v1/` and
`https://forge.example.org:0443/api/v1` are the same instance as
`https://forge.example.org/api/v1`, while another port, scheme or path case is another one. Bot
logins compare ignoring case, in the guard and in every check of a fix's authority, of its PR's
author and of its branch's cleanup alike.

The same holds for an assessment's delivery (its source and adaptation proposals) and for a fix
task's PR and branch: a fix task's policy froze the instance at admission, which admits a row
only on the instance its assessment froze. One instance guard enforces it. Every step for a row,
an assessment's delivery or a fix task checks it at its entry and, on another instance, leaves the
row or task as it is: no request is sent for it, not even a read, and its state, stored reads,
queued writes, PRs and holds stay. The forge handles of these steps come only from the guard, so a
step that missed its entry's check still cannot reach the other instance; a test holds fix tasks'
code to the guard, and the reporter's forge access is private to it.

While the forge is configured with another instance:

- The reporter's steps skip the row and note why on it ("left as it is: … is now another forge
  instance"). The delivery of a pending row and a queued issue close are looked at again five
  minutes later; reconciliation, issue reads for admission and confirmations skip the row on each
  pass. The delivery gate stays unsettled, noted on the assessment's waiting fix rows. The
  read-only checks of a retired assessment's unreceipted delivery wait likewise while the forge of
  its source or of a repository it may publish to is another instance. A row is checked on its own
  forge before every settlement, so a retired assessment's row, or one whose delivery check failed,
  is not superseded there either, also when it reports on a read-only repository of another forge.
- Admission leaves the row out. An arriving fix result, whatever its outcome, waits like for a
  confirmation of its issue (`fix.confirmation_awaited`), and maintenance neither resumes nor
  escalates it there. Once the forge points back, a proposal or "no longer applies" waits for the
  reporter's confirmation, which it gives only on the fix's instance; any other outcome goes on
  at once. A rejected result, also one whose validation did not finish, waits likewise and then
  goes to a person. So does a result whose delivery a restart
  interrupted: startup neither schedules a delivery retry nor asks a person.
- Local recovery leaves a fix's lost or transiently failed attempt as it is: its lease ends, but
  no replacement is queued, no retry is used and the task is not handed to a person until the
  forge points back. A held fix is not taken back from its person for a transient failure either.
- Maintenance neither reconciles a fix PR nor observes the PR of an ended fix task, and does not
  retire the fix of an ended row or look up its lost publication: the row notes why. A queued
  cleanup of a fix's branch stays queued, untried, and moves five minutes back in the queue each
  time, so that waiting cleanups never take up the batch of other ones.
- **Try again**, **Retry publication** (also with a workflow-file authorization) and revision
  requests of a fix are refused, before anything changes. A revision is refused also while the
  forge of any other repository its policy froze, read-only context included, is another
  instance: it would read its inputs there.
- Attention does not count a person's reply on the row's issue number as one on an improvement
  issue: on the other instance the number names another issue.

Once the forge points at the instance again, everything continues where it stopped.

## Fix tasks

A new task kind, `improvement`, fixes one issue. Fix tasks exist only for rows ArtiDezi opened in a
`read_write` repository; people's issues with the label are never fixed, and acting on them is a
separate trust decision.

### When a fix is due

A fix starts only after the assessed change's delivery has settled, so the agent sees the debt on
the target. That is the case when none of the task's adaptation proposals is still open and either
one of them was merged or the source is closed (merged or not). Until then the row shows **Waiting
for #N to land**. If nothing was merged (the source closed unmerged and every adaptation was closed),
the fixes become due anyway and the agent is told the change did not land: much of that debt may no
longer exist on the target, and "no longer applies" is then the expected answer.

This gate reads its own observations rather than the assessing task's state, since discovery retires
assessments when their source closes and ordinary reconciliation skips terminal tasks. While any row
of an assessment waits for it, the reporting step refreshes that task's recorded proposals and
publication plans (including plans without a receipt, looked up by branch) and the source's state
once per discovery interval of the project (`poll_interval_seconds`), with read-only requests on
its lane. A failed or incomplete read leaves the gate unsettled; a plan whose proposal cannot be
found counts as open until a read shows its branch has no open proposal. Settling records
`improvement.delivery_settled` (landed or not) on all of the assessment's waiting rows at once, and
they join the admission queue together.

### Admission and batches

Fix tasks are admitted per project by the maintenance step, in batches. A batch is the due open rows
of one assessment. A **slot** is taken by every row that has a fix task that is not terminal
(`working`, `waiting_to_retry`, `awaiting_review`, or `needs_human` while its latest attempt is an
accepted proposal or "no longer applies" result still to deliver), a fix PR that is not merged or
closed, whatever its task's state, or a publication its fix task planned without a recorded PR that
no read of the task's branch has resolved yet; a row counts once. So a waiting retry keeps its slot,
and so does an open fix PR whose task a person closed, also when the response that created it was
lost, while a fix task that failed, was rejected or asked a question gives its slot up until a
person acts on it. `max_open_fix_prs` is the number of slots. A revision of a fix task that gave
up its slot takes a free one like a batch of one: it is refused while every slot is taken, and it
does not wait behind waiting batches, which were queued after it. Automatic recovery follows the
same rule: a transient failure that a pool's newly enabled `transient_failure_retries` would run
again is adopted only into a free slot, without using a retry before; each maintenance pass looks
again, before admission, so it resumes once a slot frees. A row with an
open fix PR never gets another fix task. The oldest waiting batch is admitted:

- whole, when it fits into the free slots;
- otherwise, only when no slot is taken at all, with as many rows as there are slots, oldest index
  first; its remaining rows form the next batch of the same assessment.

A later batch never starts before an earlier one. Admission creates all of a batch's tasks in one
transaction. It runs in the maintenance pass, for projects whose current configuration still grants
the issue writes (a `publish` assessing handler) and permits `publish_adaptation_merge_requests`,
which fix PRs need like any other PR ArtiDezi publishes.

Admission sends no issue request: it runs inside the serialized controller operation, and a slow
or heavily commented issue must not keep worker results and verdicts waiting there. The
[reporting job](#reporting-is-its-own-delivery) instead reads the issues of each project's earliest
waiting batch, under its lane, deadline and pause rules, at most 8 rows per pass, again once a read
is ten minutes old: the issue must still be open, labelled and the planned issue by the bot with
the marker, and the read keeps its title, body and latest 20 comments (on GitHub only the comment
pages holding those; Forgejo and Gitea do not page an issue's comments, so they list them all). An
issue that ended ends its row as reconciliation does; one that is no longer ArtiDezi's is stored as
such. When the forge's configured instance (provider, API base URL or bot login) is no longer the
one the assessment froze for the row, nothing is read: the row's issue number would name another
issue there, so the row and its last read are
[left as they are](#rows-of-another-forge-instance), and admission checks the same before it uses
that read. Admission builds each task from that stored read when it is at most 30 minutes old, and
otherwise lets the batch wait for the next pass; a row whose issue is no longer ArtiDezi's is left
out until a person acts. The transaction that admits the batch checks again that every row still
waits and that its issue was not read again since the read its task was built from. **Try again**
clears the row's read, so its new task starts from a fresh one. Fix tasks are queued like other work and run as workers free up; they do not count
against discovery's `max_active_tasks`. There is no publication barrier: each fix PR is published
when ready. A batch usually finishes within hours, so its PRs reach the same daily digest and can be
reviewed in one sitting.

### Input and outcome

The task freezes a policy with the issue's repository as its only `read_write` repository (the
project's other repositories become `read_only` context), `merge_request` delivery and no merge,
approval or tag effects. It freezes the current target base, the finding's structured fields from
the accepted result (the controller's record of what the agent proposed, still rendered as data,
not instructions), and the issue's title, body and latest 20 comments as untrusted forge data, from
the reporting job's read that admission used. People can add context in comments; no comment is a command. The prompt asks for one focused
change and to re-locate the anchors on the current base.

Before a fix task's effects that act on the issue's behalf (publishing or updating its PR,
commenting on or closing the issue as "no longer applies") the issue must be confirmed: still open,
labelled and the planned issue by the bot with the marker. The controller sends no issue request for
this, since it acts inside the controller operation, where a slow issue forge would keep worker
results and verdicts waiting. The [reporting job](#reporting-is-its-own-delivery) confirms the
issues of fix tasks about to act instead, under its lane, deadline and pause rules, at most 8 per
pass: first tasks whose accepted result waits for a confirmation, then tasks whose attempt is still
running, so that their result usually finds one, again once a confirmation is five minutes old.
Within each group the least recently attempted issue goes first. It
stores the confirmation on the row with the fix task and attempt it was read for and the time
(`fix_confirmation`); an issue that ended ends the row as reconciliation does, and one that is no
longer ArtiDezi's is stored as such; for a forge that is now another instance nothing is read or
stored, and the result keeps waiting. Every attempt is recorded on the row with its fix task and
time (`fix_confirmation_attempt`); a failed read also records the error, since when reads have
failed in a row and how many, and backs off (one minute, doubled per further failure, at most 30),
so issues whose reads keep failing, such as ones the forge no longer lets the bot read, never
occupy every pass and hold up other fixes, in this project or another. A confirmation that runs out
of the pass's deadline counts as a failed read too, so a forge too slow for every pass backs off and
escalates like one that fails; one stopped by a pause of automatic work does not count. A successful
read ends the run of failures. When reads have failed for three hours while the accepted result waits,
maintenance hands the task to a person (`fix.confirmation_escalated` with the reason, then
`needs_human`; **Fix needs attention**); a person who retries its publication gives it another three
hours, counted from the later of the escalation and the person's latest retry
(`publication.retry_requested`, also through a workflow authorization). The effect goes ahead
only on a confirmation for the same task and attempt that is at most ten minutes old; a row that
ended or an issue that is no longer ArtiDezi's retires the task as below. Without one, the accepted
result waits (`fix.confirmation_awaited`, `waiting_to_retry` under a delivery hold that uses none of
the [delivery retries](lifecycle.md#delivery-retries)) and maintenance resumes it once a
confirmation exists or the row ended. No effect acts without a fresh confirmation, including
a person's **Retry publication** (and the workflow authorization that retries it): a fix task's
retry delivers its validated result through the same gates as on arrival (current fix authority,
a fresh confirmation, retirement of a fix whose row ended), so it also takes back a "no longer
applies" result. **Revise** applies only to incoming changes; a fix's revision queues an attempt
under the current fix authority, and its result passes the same gates. Retirement and recovery have gates of their own: a confirmed closure of the
issue permits closing the task's own PR under the ownership checks below, and a recorded issue-close
plan is completed by reading the issue: closed by the bot after the plan records the receipt and
finishes the task without another write.

Outcomes:

- `proposal`: one commit series in the issue's repository. The controller publishes a PR titled
  `Fix #<n>: <issue title>` from `artidezi/<task id>`, labelled like the issue, with `Fixes #<n>.`,
  the summary, collapsed evidence and "Human review and merge are required." Verification recipes,
  `allowed_paths`, protected CI paths and publication recovery apply as for any proposal. An
  observed merge of the fix PR marks the row `fixed`, which permanently ends fix scheduling for it,
  and the task is `done`. The forge usually closes the issue itself, but not always (GitHub ignores
  closing keywords for PRs into a non-default branch). The merge is observed by the task's
  reconciliation, for a fix PR whose task a person closed by a read of the PR in maintenance, and
  also by every other read that finds it merged: a close for "no longer applies" or for retirement,
  and a revision about to update it. Each records the same outcome (`fix.merged`): the row is
  fixed, the issue's close is queued while the row is open, and a fix task that is not terminal is
  `done` (a closed or retired one keeps its state); the revision or close then stops. The PR's
  terminal receipt is stored in one transaction with what follows from it (the row's `fixed` flag
  and queued close, or its `declined` flag, and the task's new state), so a crash never leaves a
  merged receipt whose outcome is missing, which reconciliation of open PRs would skip. The
  retention pass, which observes other retired tasks' PRs, leaves fix PRs to these paths. The reporting step then reads the
  issue: one the forge closed just ends the row; one still open gets a comment naming the merged PR
  and is closed, as authorized, planned and receipted issue writes (`fix.issue_comment_planned`,
  `fix.issue_commented`, `fix.issue_close_planned`, `improvement.issue_closed`). A lost comment is
  found by its marker (`<!-- artidezi:improvement:<finding id>:close -->`); a lost close by reading
  the issue. Forges do not say who closed an issue, so a closure after the plan counts as the
  receipt. Temporary failures retry on the delivery-retry schedule; other failures, and used-up
  retries, record `fix.issue_close_failed` (**Fix needs attention**).
- `approve_untouched` means "no longer applies": once the issue is confirmed, the controller closes the
  task's own open fix PR if it has one (below, with `fix.close_planned` and its receipt), queues the
  issue's close with a comment carrying the agent's summary and the base commit
  (`fix.no_longer_applies`), and the task is `done`. A PR found merged instead counts as the fix,
  as above, and nothing is queued for "no longer applies". The reporting step comments on and closes the
  issue as above, so an interrupted sequence continues where it stopped.
- `needs_human` and `failed` follow manual-task handling and give **Fix needs attention** items.
  Fix tasks have no automatic reevaluation.

Fix PRs always wait for human review in this version. A later `merge_fix_prs` setting could reuse
[adaptation merges](pr-discovery.md#adaptation-merges).

### Conflicts

During reconciliation of open fix PRs, the controller runs the in-memory merge check used for
[incoming changes](pr-discovery.md#frozen-input-and-result-handling) against the current target.
When the PR no longer merges cleanly, it starts a revision of the same task on the new base: the
agent redoes the fix and the existing PR is updated with a lease on its recorded head, as a proposal
revision does today. A revision that answers "no longer applies" closes the PR and the issue as
above. Each fix task gets at most two such revisions; after that, or when someone else pushed to
the branch, the PR waits for a person (**Fix needs attention**).

The check runs only when the target moved past the fix's recorded base, and once per pair of
target and PR head (remembered in memory, so a restart repeats it once). A revision records
`fix.conflict_revision` with the conflicting paths and is queued like a person's revision request,
with feedback naming the new target and paths. The event is committed with the revision's attempt,
so only queued revisions count: one that fails before (for example while current configuration no
longer permits the fix) uses none and is tried again on the next check. A PR that waits for a person records
`fix.needs_attention` once per head and target; its task stays `awaiting_review`, so a merge or
close of the PR is still observed. A failed check is logged and repeated on the next tick.

### Failed verification

A fix's proposal whose only validation problems are failed verification steps is revised once per
fix task (`revise_failed_fix`), like a person's revision request: the new attempt resolves fresh bases and gets
the previous commits. `fix.verification_revision`, with the failed attempt and its problems, is
committed with the revision's attempt, so a restart queues no second one. Any other problem,
a second failure or a revision that cannot be queued goes to a person. Incoming changes have the retry
of a [failed run](lifecycle.md#reevaluation) instead.

Every revision's prompt, also one a person asks for, shows the last 4 KiB of stdout and stderr of
each failed verification step, fenced as untrusted output.

### Closing, declining and retiring

ArtiDezi reconciles every row whose issue is not known to be closed, report-only and declined ones
included, on each discovery scan of
its project: one complete listing of the label's open issues per repository, then an individual
read of each recorded issue missing from it. The read tells closed (with the closing time), open
without the label, deleted (not found) and inaccessible apart. Forges also answer "not found" for
existing issues when the repository's issues are disabled or not readable to the bot, so an issue
counts as deleted only when an issue listing of the same repository succeeds; otherwise the read is
inaccessible. Closed, unlabelled and deleted rows
end as `closed`, `unlabelled` and `gone`; an inaccessible read keeps the last state and is retried on
the next scan, shown on the row. The reporting job does this reconciliation, at most once per
discovery interval per project, together with the gate checks; a row whose issue close is queued is
left to that close, and a row of another instance is
[left as it is](#rows-of-another-forge-instance).

When a row ends, its fix task (if not terminal) is retired: queued or leased attempts are cancelled
with their leases revoked and a result arriving later is not published. Before that, and before a
terminal fix task's PRs are observed, every publication the task planned without a recorded PR is
looked up by its branch in any state, since a creation whose response was lost leaves a PR without
a receipt. The bot's PR from that branch into the configured target is recorded (at its observed
head only when the task planned that head), and the read is recorded as `fix.publication_recovered`,
also when it finds none; a failed read leaves the task as it was for the next pass. A fix task
about to publish into a repository it planned a publication for without a receipt looks the same
way first: an open PR is recorded and revised; one a person merged meanwhile is the fix, its merged
receipt stored with the `fix.merged` outcome in one transaction (the row is fixed, the issue's
close is queued while it is open, the task is `done`); one closed unmerged declines the fix unless
the task planned that close, and closes the task. Nothing is published in either case, and the
plan's slot is released. Independently of any task
state, including a task a person closed, every open fix PR of the row is closed with the comment "Closed because #N was closed" under the
[supersession close](pr-discovery.md#frozen-input-and-result-handling) ownership checks (bot author,
`artidezi/` branch, recorded head) and its branch is cleaned up. The close has a plan
(`fix.close_planned`) and receipt, so a restart repeats only an unfinished close. A PR that someone
else changed is left open and recorded on the row as an ownership conflict (**Fix needs attention**),
without reopening a terminal task; it keeps its slot until it is merged or closed. The conflict is
recorded once per observed head (`fix.close_conflict` on the fix task, `improvement.fix_left_open`
on the row). Retirement and these closes run in the controller's maintenance, which holds the
publication credentials; the issue reads that end rows stay in the reporting job. For an unlabelled
or deleted issue the comment says "Closed because #N no longer carries the label" or "… was
deleted".

A fix PR closed without merging, while its issue stays open, sets the row's `declined` flag, which
is separate from the issue's state: no new fix task starts for it, and reconciliation continues. A fix task
closed by a person, by contrast, leaves its PR open; the PR keeps its slot until it is merged or
closed. The Improvements page offers **Try again** (a new fix task in the next batch);
closing the issue resolves it. `POST /admin/v1/improvements/{finding_id}/try-again` (body
`{"actor": …}`) does the same. It applies to
an open fix row that is not fixed, whose last fix task is terminal (or which is declined) and that
has no open fix PR; it clears the `declined` flag and records `fix.retry_requested`.

## Visibility

**Task page.** The assessing task has an **Improvements** panel under "Published changes": one row
per finding with the issue link and title, the fix PR and its state, or why the fix waits, and the
same badge as the Improvements page below. A finding that never became an issue of its own shows
what happened to it instead: Would open, Already covered, Skipped as duplicate, Not raised again (a
closed issue had the same title) or Dropped as superseded. The page keeps refreshing after the assessment finished while a row can still
change: its verdict awaits delivery, its issue is open or a fix PR is open. A task offered the feature that found nothing says "None found (level: …)"; one
whose findings were rejected or not offered says why. Fix tasks link both ways ("Fixes #12 · found
in Task #31"), and the task list shows their origin as **Improvement**. A held fix task whose
accepted result is a proposal or "no longer applies" offers **Retry publication** beside revision
requests, as incoming changes do; it delivers the same result through the gates above without
another worker run.

**Improvements page.** A new navigation entry, styled like Incoming changes: project filter, search,
**Open** and **Closed** tabs, 25 rows per page. Each row is one issue ArtiDezi opened: repository and
number, title, "found in Task #N" and a badge:

- **Waiting**: for its change to land, for a free slot or for an earlier batch; the reason is shown.
  A row waiting for a slot names what holds one, from the same rows admission counts
  (`fix_slot_holders`): a fix task that needs a person first (one with an open fix PR or a result
  to publish), then an open fix PR, a fix in progress or an unsettled publication, with a count of
  the others.
- **Fix in progress**: a fix task is working.
- **Fix ready for review**: a fix PR is open.
- **Needs attention**: the fix task needs a person, its PR was declined, or a write failed.
- **Report only**: the issue is in a repository ArtiDezi does not change.
- **Fixed**, **Closed**, **Label removed** or **Deleted**: how the issue ended; Fixed once a fix PR
  merged.

The page reads only ArtiDezi's records, updated by the scans above; it makes no forge request. It
lists issues of the projects a user may read, and its navigation entry counts their open issues.
**Try again** shows on rows whose fix was declined or closed without a PR, for users who may change
the project.

**Attention and digests.** Only steps that need a person become [attention items](attention.md),
all of kind Decision:

- **Fix ready for review**: an open fix PR, from the `awaiting_review` classification of the fix
  task, labelled for fixes.
- **Report only**: an open report-only issue, subject `improvement:<row id>`, until it is closed.

Items are named by the issue, such as `org/role #12` with the issue's title, and link to the fix
task, or to the issue's row on the Improvements page when no fix task works on it.
- **Fix needs attention**: a fix task needing a person, a declined fix, a conflicting or failed
  write, or rejected findings. Problems that leave nothing to act on (a write that never opened an
  issue, findings rejected or missing) resolve after 14 days.

Opening an issue notifies nobody by itself: its fix PR follows, and the PRs of one batch usually
reach the same digest.

People's comments: observation skips threads ArtiDezi authored today, and bots' issues get no
history reads. ArtiDezi's improvement issues (recorded rows) in observed repositories are instead
handled like bots' pull requests in every step: enrollment, history backfill, catch-up after a
listing too large, and overflow. Recording a row marks an already stored thread's history for
reading. Classification gives `bot_comment` when a person replies, resolved by a later reply from
someone else or by closing the issue. This item stands on its own, also while a fix PR is open, so
a reply is never hidden behind an already delivered review item. Report-only repositories are
observed only when a project watches them.

## Storage

Migration `0025_improvements.sql` adds `improvement_findings` (attempt, document hash, state and
reason) and `improvement_issues`: finding ID, task, attempt, entry index,
repository and frozen forge identity, kind (fix or report-only), entry (`new`, or `covered` with
the issue it names), title, state, issue number and URL, retry count and next retry time, declined
flag, current fix task, last observation and its result. Migration
`0027_improvement_issue_snapshots.sql` adds the reporting job's cached issue listings
(`improvement_issue_snapshots`, per forge, repository and label);
`0029_improvement_issue_snapshot_identity.sql` adds the instance each was taken from, and
`0032_improvement_issue_snapshot_closed.sql` its closed issues (`closed_issues`, `closed_omitted`). Migration
`0028_improvement_fix_contexts.sql` adds the reporting job's read of a waiting fix row's issue to
its row (`fix_context`, `fix_context_read_at`). Migration `0030_improvement_fix_confirmations.sql` adds its
confirmation of a fix task's issue (`fix_confirmation`, `fix_confirmed_at`), and
`0031_improvement_fix_confirmation_attempts.sql` its last attempt at one, with the run of failed
reads (`fix_confirmation_attempt`). Events remain the
audit trail; the table is the index the reporting step, scheduler, page and attention projection
read. Every state change and its event are written in one transaction.

## Out of scope

- Fixing issues opened by people, or acting on comments as commands.
- Fixing debt in repositories outside the project.
- Automatic merging of fix PRs.
- Improvements from manual tasks.
