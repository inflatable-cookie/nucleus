# Orchestration contract

[Spec 070](../specs/070-small-engine.md) defines the Rust task lifecycle. This
contract owns its operating rules. The [service boundary](service-boundary.md)
owns process custody, client authentication and host access.

## Invariants

- Preserve task, repository, branch and PR identity across retries, revisions
  and recovery. Keep prior runs, verdicts and delivery evidence in history.
- Authenticate the current run before accepting its report. Revocation ends
  the run's ability to steer the task. It keeps custody of any possibly live
  turn until that turn settles.
- Record intent before a side effect. A timed-out or incomplete observation is
  unknown. Require positive evidence of absence, readiness or custody before
  creating, replacing, terminating or deleting anything that depends on it.
- Merge at the exact approved head or through authorized acceptance recorded
  for that same head. Remove a worktree only after a fresh custody and clean
  status check. These are the two [hard gates](../specs/070-small-engine.md#hard-gates).
- A brief and bound planner guidance define execution scope. A plan, lane
  document, PR comment, read projection or observed merge is evidence.
  Decisions requiring a planner or operator remain with that authority.
- Keep a blocked task owned. `next` explains its recorded wait and available
  commands. Describe a stuck case as a papercut. Generalize the lifecycle rule
  or use an existing exit, following [the repository working rules](working-rules.md).

## Daemon owners

The [core task model](../../../engine/crates/nucleus-core/src/model.rs) stores
task identity, brief version, phase, run, PR and verdict. The
[pure lifecycle decision](../../../engine/crates/nucleus-core/src/decision.rs)
uses the current state and observations to choose the next action. The
[service](../../../engine/crates/nucleus-service/src/lib.rs) serializes state
changes and coordinates work under the task fence. Its [scheduler pass](../../../engine/crates/nucleus-service/src/pass.rs)
owns external observations, deadlines and effects. The
[store](../../../engine/crates/nucleus-store/src/lib.rs) commits state with
its audit event. Plan, lane, item and decision writes use their
[planning owner](../../../engine/crates/nucleus-service/src/planning.rs).
Task, host and forge actions cross their own service interfaces.

### Shared task reads

The board, `next` and the native task row read the same durable task facts and
current attention state. The operator sees actions that require the operator.
Planner questions, capacity and scheduled retries keep their own waits.
Ordinary task and planning reads use local state. Preflight describes the
available action. Ordinary `done` is offered as `pending` from local task,
authority and role checks; submitting it verifies planner standing and forge
evidence. One conditional preflight reads external evidence when `next`
opens: for a planner whose authority needs merge-hold standing (a
planner-owned merge hold, and the caller is not the origin planner), `next`
resolves the responsible planner, which may exact-read the origin thread
from the host when that thread is absent from the held shell.
Applying a command still rechecks the current record and any required
external evidence at the effect boundary. See [attention](../../../engine/crates/nucleus-service/src/attention.rs),
[task rows](../../../engine/crates/nucleus-service/src/task_rows.rs) and
[command decisions](../../../engine/crates/nucleus-core/src/command.rs).

A lifecycle command that needs a PR head, or report completion's open-PR check,
reads GitHub with the task fence free ([Spec 070](../specs/070-small-engine.md#pass-and-persistence)).
It then retakes the fence and rechecks the row, caller, dependencies and
eligibility, plus the report artifact and idle worker for completion. A changed
row, merge record or observed head refuses the command as stale.

## Identity and authentication

### Submission and instruction source

Admit one task from an approved brief or an eligible lead or papercut. Record
its repository, immutable identity, public per-repository reference and brief
version. A task may enter at review with a named external PR and exact head.
Check prerequisite identities before dispatch. A later brief edit creates a
new version through an authorized command. Lane evidence and history remain
available without expanding what the task may do. The [planning model](../specs/070-small-engine.md#planning-model)
sets the scope of plans and item promotion.

### Runs and callbacks

Reserve a distinct launch instance with a pinned role, profile, prompt and
credential. The task has a retained worker and an independent reviewer. T3
runs are children of the task's provider-neutral ACP session. Reuse the current
retained thread when its role, profile and custody allow it. A provider or
profile change may open a new child. Positive absence, rather than an unknown
read, can release a missing binding. Keep a revoked run fenced while any turn
may still be live. Accept one authenticated result for the run. An identical
replay can return the existing outcome, while a conflicting replay or wrong
review head refuses. Each new run receives a read-only (`0400`) report ticket
in its own private scratch directory; roles send JSON to the report CLI on
stdin and never write the report to the ticket. Its mode prevents accidental
writes, not deliberate removal or replacement by the same OS user, and existing
runs retain their original bindings across upgrades. See
[launch handling](../../../engine/crates/nucleus-service/src/pass.rs),
[ACP parenting](../../../engine/crates/nucleus-hosts/src/parenting.rs),
[report checks](../../../engine/crates/nucleus-core/src/command.rs) and
[ticket storage](../../../engine/crates/nucleus-service/src/ticket.rs).

## Dispatch and workspace

Admit eligible tasks in recorded order. Before entering Working, check the
current mode, prerequisites and global, project and checkout capacity. Apply
the same gate to report-only work. Repeat it before reserving the worker.
Pausing controls launches and leaves task commands available. Stop revokes
live runs and waits for settlement. Per-task holds keep their own scope and
reason. Preserve usage levels, profile selection and subscription pauses.
[Spec 052](../specs/052-usage-level.md) and [Spec 053](../specs/053-demand-based-selection.md)
own selection. Confirmed provider limits pause the eligible group, and a
manual suspension stays in force until an operator edit. See the
[scheduler](../../../engine/crates/nucleus-service/src/schedule.rs) and
[profile gate](../../../engine/crates/nucleus-service/src/profiles.rs).

Use the configured allocator and recorded checkout. The checkout, branch and run
scratch are bound before handing work to the worker. Follow
[worktree handling](../../../engine/crates/nucleus-work/src/custody.rs).
Sibling `[sources]` materialization ([Spec 070 ruling 33](../specs/070-small-engine.md#rulings))
is **not built** in the Rust engine; see the
[open question](../questions.md#who-owns-sibling-sources-materialization).

### Checkout start

A brief task's checkout starts from the published base. Nucleus fetches
`origin`'s base branch into the registered repository, which moves only the
remote-tracking ref. A start leaves the local branch and working tree as they
are, however far behind. A task branch left by an earlier allocation keeps its
head when the published base already holds it and it contains the prerequisite
merges below.

The scheduler uses a change permit for this fetch, with a two-minute
work-volume deadline and Git's 30-second fetch bound.

The start must contain the recorded merge commit of every prerequisite that
landed on the same repository and base. A failed fetch or commit lookup
reports the Git failure. A missing landing names the prerequisite.
Nucleus never falls back to the local head.

Review-entry admission reads the PR base from GitHub, verifies that it belongs
to the selected repository, and records the branch for later review and merge.
If the base cannot be verified, admission fails. If the PR is retargeted later,
the task waits and reports the base change.

Review-entry author models come from the planner's declaration at admission (`task.add --review PR_URL HEAD --author-declaration FILE`, or `declare-author-models` while the task is unlaunched). With none, Nucleus reads `Co-Authored-By` trailers from the PR's commits at the first reviewer launch. Only a trailer naming one versioned Claude, GPT or Gemini model counts, and a failed read counts as no models. A declaration needs one to sixteen concrete `provider/model` identifiers. Missing models never hold the launch ([Spec 070 ruling 74](../specs/070-small-engine.md#rulings)).

A review-entry task keeps its intake identity and workspace, and requested changes start the revision worker there.

Review-entry tasks start at their recorded head. Nucleus verifies the
registered checkout against its configured branch. Lane-backed report-only
tasks start at their pinned planning commit; report-only tasks without a lane
capture no planning commit and start from the fetched published base like an
ordinary brief task.

Worker assignments name the published base by its `origin/` ref. Before
preparing a PR review assignment, Nucleus fetches the PR base into its
remote-tracking ref. The assignment gives the fetched commit and the exact
PR head as a three-dot diff, independent of the local base branch.

Reviewers use check-only formatting commands. If a review checkout is dirty,
Nucleus records a `DirtyReview` planner question with Git's status paths and
retains the checkout. After preserving or cleaning the changes, the planner
uses `nucleus move <task> reviewing` to start a fresh review. A wrong clean
head remains a separate workspace-head mismatch.

#### Reused checkout folder names

A project may opt in to `reuseCheckoutFolders` (off by default, configurable in
Settings → Projects and the project settings route) so new ordinary brief task
checkouts use the lowest free stable folder name (`<repository>-01`, `-02`, …)
in the repository's existing bucket instead of `ns-<task id>`. This is not a
warm pool: every task still creates a fresh worktree on branch `ns-<task id>`
and retires it by full deletion. Turning the setting off returns new tasks to
`ns-<task id>` while existing tasks keep their recorded path. Batch shards,
sibling checkouts and review-entry checkouts always keep their default names.

At allocation, Nucleus claims the chosen path durably in `tasks.checkout_path`
under the per-repository checkout allocation lock before creating the worktree;
a crash between claim and creation keeps the claim with its task, preventing
another task from sharing the path. Tasks without a recorded path fall back to
the deterministic `ns-<task id>` path. A candidate name is free only when no
unfinished task records it, nothing exists at the path (folder, Git worktree
registration after pruning stale metadata for that path, trash entry, retained,
quarantined or dirty checkout, or pending cleanup obligation), and no live
process has its working directory under it. When unsure, Nucleus skips to the
next slot and falls back to `ns-<task id>` if no name can be proven free.
Reused-name checkouts bind both the checkout path and the task ID into the ACP
session ID and T3 parent thread ID so consecutive tasks at the same folder
never share a session or thread; `ns-` and legacy checkouts keep their existing
path-only IDs. If a finished task's archive pass is reopened after a
successor (whether still active or already finished) has claimed its reused
folder name, the finished task archives its own T3 threads and treats its
checkout as already gone without opening a cleanup obligation against the
successor, while the latest owner retains normal terminal retirement of its
folder. If a terminal task is reopened after another task (active or finished)
claimed its reused folder, Nucleus clears the reopened task's recorded path so
it re-runs the free-name proof and records itself as owner on its next
allocation.

Reused checkout folder names require the worktrees root to live on Oxide's
registered permanent drive (where Oxide keeps `target/` inside the worktree
rather than symlinking `target/debug` to a path-keyed output folder). Nucleus
reads `oxide pool describe --json`, accepting only schema
`oxide.pool.describe/1` with `removable.mode == "permanent"` and
`removable.available == true`, and compares filesystem device identity
(`st_dev`) between the worktrees root and `removable.mount_point` (never path
prefixes). Any other schema, missing or failing `oxide`, unavailable drive,
non-permanent mode, or different device refuses enabling the setting with a
plain reason; allocation re-checks the drive (briefly cached) and falls back
to `ns-<task id>` whenever the check fails.

### Registered checkout after a merge

When a task's merge is observed, whether Nucleus merged it or accepted an
external merge, Nucleus fetches the published base into its remote-tracking ref.
Git cannot coordinate a local fast-forward with a concurrent branch switch, so
the operator owns local advancement. Nucleus leaves local branches, the index
and working files as they are, regardless of which branch is checked out. If
the local base still needs the landing, task history records
`checkout_not_updated` with the reason and points the operator to the local
update. An unsuccessful fetch or history check records its reason in the same
event.

The check runs once per observed merge beside closeout. Closeout proceeds
independently. Brief tasks start from the published base once the registered
checkout passes its usual verification. A restart can drop a pending check.
See [the update](../../../engine/crates/nucleus-service/src/checkout_update.rs).

### Wait states and prerequisites

Record first-dispatch prerequisites and deliberate post-dispatch waits as
separate task facts. Dependency edits reject and name cycles across
first-dispatch prerequisites and unreleased waits. Missing or cancelled
prerequisite work needs an owner edit. A hold and a dependency wait are
independent. On release, the scheduler observes current capacity and preserves
the task's identity and order. The
[dependency owner](../../../engine/crates/nucleus-service/src/dependencies.rs)
and [Spec 070 commands](../specs/070-small-engine.md#commands) own the precise
updates and exits.

### Holds on worker questions

A planner answers a worker question with hold intent through one command,
`nucleus answer TASK hold REASON`. The answer closes the question and places the
hold together, so dispatch never sees the answer without the hold. A hold placed
with `nucleus hold TASK REASON` on a working worker closes its open work question
too. A reviewer's question is not closed by a hold. The hold reason is the record.

While the hold stands, Nucleus starts no worker turn. A question from a worker is
refused. The first assignment of every worker tells it to acknowledge a hold with
a `blocked` report, and Nucleus accepts that report under the hold.

On release, `nucleus release TASK --note TEXT` resumes a held worker task once.
The turn carries the hold reason and the release note. The note is optional. A
release without a note still carries the reason. Release keeps the worker's
outstanding instruction and its gates: a base-fix wait, a required new head and a
check rerun stay in force, and the hold text is appended to the instruction. An
open question that is not the worker's question stays open.

A worker whose run is still running when the planner releases has not
acknowledged the hold yet. Its run keeps its credential. Its `blocked`
acknowledgement starts the one resume turn. A run that ends without a report is
reminded to report first, and the queued hold text rides with its next turn. A
worker whose run already sent a finished report does not resume. That report
settles the hold without a turn, and any queued note is dropped.

A worker turn that was reserved but never sent when the planner releases carries
the text frozen before the release. Nucleus retires that reservation when the host
proves it unsent. Otherwise it revokes the reservation, and the host's observation
clears it once the instance is quiescent. Either way the next turn is prepared from
the queued continuation with the hold reason and the note. A revoked unsent turn is
never sent.

An accepted `blocked` acknowledgement is kept as a replay receipt for its instance,
whether the release comes before or after it. A lost reply can be retried
identically after the run is revoked and after the next turn is reserved. A
different report from that instance is refused.

### Role inactivity

When a running role, or a role idle without a proven terminal run, has no
observed thread update for one hour after its send, Nucleus marks it Needs
attention and names the inactivity. A fresh update clears the signal. Nucleus
notifies the responsible planner once per quiet spell, with the role, profile
and recovery command. If the notice has no route or is known unsent, Nucleus
retries at most once every five minutes and when the planner route changes.
An uncertain delivery stays claimed and is never resent blindly, including
after a service restart. Fresh progress permits a later notice. This is
advisory: it does not stop, retry or replace the run, and an unavailable or
incomplete host observation is not proof of inactivity. See
[attention](../../../engine/crates/nucleus-service/src/attention.rs) and
Spec 070 rulings [88 and 93](../specs/070-small-engine.md#rulings).

### Orphan worktree after a timed-out create

Use exact checkout and branch evidence before adopting or repairing a partial
create. Before any role is sent, the engine can quarantine a partially
initialized checkout under the task fence and allocate from the verified
start. After moving the checkout, the engine releases its verified initialization
lock and removes the Git registration only while the checkout path is absent.
Quarantine pruning preserves ownership proof when a removal needs retry. An
entry that cannot be pruned is reported once and skipped; the sweep goes on.
Workspace observation errors receive the bounded recheck in
[Spec 070 ruling 37](../specs/070-small-engine.md#rulings).
After repairing the checkout, the owner can use Recheck at the version shown by Next. See the [quarantine implementation](../../../engine/crates/nucleus-work/src/quarantine.rs).

### Work volume outages

Checkout, run scratch and checkout Git calls run on their own threads, outside
the state lock and under a deadline. API reads and run reports answer while such
a call waits, and the pass rechecks the task row before its next send. A call
past its deadline can start no further mutation, including a fetch. A hung read
never holds back later calls; once sixteen of a task's calls have not returned,
each further hung call delays that task's next ones by five minutes. A mutation
already started holds back its task until that mutation ends. Neither elapsed
time nor a returned volume releases it, because neither proves it can no longer
take effect. Git's own bounds end a Git mutation. A published-base fetch holds
back its whole repository the same way. A task held this way waits with the held
step and its age, and the log records it once the step is a minute old. Only a
call which never returns needs a restart; other tasks, the pass, API reads and
run reports carry on (planner ruling, 2026-11-27). A quarantine stopped after
its move stays pending for the owner to check.

Retirement's run-scratch lookup uses the retiring task's volume custody. Its
unreturned calls count only against that task.

Of the four scheduler passes, at most two can wait on volume changes, and
only one of those can wait on retirement. Checks have a separate permit,
leaving a pass available for work that needs no volume. When a permit is
occupied, the task returns to normal arbitration as soon as the needed permits
are free or after three seconds, whichever comes first.

A task whose work volume or layout, including its registered checkout, cannot be
verified waits with that reason and retries with a delay that doubles to one
minute. This wait never becomes a blocked checkout, and an absent path under an
unverified root is not evidence of absence. The engine creates the work and
scratch roots at startup and holds on to those directories. A missing or
substitute directory is refused and never recreated. A remounted root resumes
when it has the same directory and volume ID. See the
[work volume gate](../../../engine/crates/nucleus-service/src/volume.rs).

## Worker run

[The engine's prompt builder](../../../engine/crates/nucleus-service/src/prompt.rs)
owns shared worktree, reporting and worker/reviewer instructions, and the
[Nucleus skill](../../../skills/nucleus/SKILL.md) covers planning. AGENTS.md owns
each repository's validation and scratch rules. An assignment carries the held
brief, assigned branch, run facts, pinned context, authenticated report route
and the role's run protocol. Only relevant lane document versions travel with
it. See [Spec 070 rulings 29 and 32](../specs/070-small-engine.md#rulings).

Nucleus allocates each new run's scratch root through the Barge library on the
configured scratch volume (`scratch_preferred` for project `nucleus`, labelled
with the run key and given a 7-day backstop TTL, then pinned). It records the
allocated path and Barge root ID with the run, journals the lease before
pinning, and reuses the recorded root on resume without allocating again. All
run scratch and evidence stay inside the assigned run root, exported to roles as
`NUCLEUS_RUN_SCRATCH` for project tooling; roles never create
folders elsewhere under the scratch namespace. The run root stays pinned
through closeout. In the minute housekeeping sweep, once a task has been Done
or Cancelled for 7 days with no open cleanup obligation and no active process
in the directory, Nucleus unpins and evicts Barge run roots through the Barge
area API and removes legacy `r/<digest>` run directories, logging one summary
line per pass with directories removed and bytes reclaimed. When removing an
expired run root or a released test temp fails with a permission error,
housekeeping grants owner write and search permissions on directories inside
that root without following symlinks or leaving the root and retries once in
that pass; a root that still fails stays in place and is reported once without
repeating the log line every pass. After the guards
pass, Nucleus unpins and then evicts, and a crash in between leaves Barge
expiry to finish the eviction. See
[run scratch](../../../engine/crates/nucleus-service/src/scratch/run_root.rs).

The assignment gives workers and reviewers a separate test temp directory,
naming the canonical directory and never a path through a symlink.
**Test temp** in Settings → Projects chooses where it comes from: the registered
`RAM` volume by default, or the scratch drive for a suite whose temp does not
fit or run in RAM. The placement applies to runs that start after the change;
a resumed run keeps the placement it recorded. Nucleus asks Barge for preferred
scratch on the chosen volume, with the volume holding the configured scratch
root as the fallback when RAM is registered.
A role binds Unix sockets inside its temp, so the kernel's socket path limit
caps what it can be handed: a canonical RAM root longer than the 70-byte socket
budget is journaled in the run's lease and given back, and the scratch-drive
root serves that run with the reason logged once. The journal entry is written
before the scratch-drive root is allocated, so a refused or interrupted
placement still has a record to release, and a release Barge cannot confirm
stays in the lease until housekeeping confirms it. A RAM volume still on Barge's deep
layout is over the budget, so its projects get scratch-drive temp; a
short-layout volume hands the role its RAM root. A project set to the scratch drive
asks Barge for that volume alone and never touches RAM, and the log line carries
the placement reason so it does not read as a failed RAM allocation. If Barge
cannot place test temp on the scratch drive, Nucleus uses a child of run scratch
and logs the reason once for the run.
Barge allocation, pinning and release use the library directly. Run evidence,
logs and prompt files stay on configured scratch.
A receipt beside the run's scratch claim freezes the selection across retries.
`<run scratch>/tmp` stays a symlink to the Barge root for the engine's recovery,
and is never the directory the assignment names.
Nucleus journals Barge allocations and pins the root it assigns with reason
`Nucleus test temp`. Unpinned allocations can expire. In the minute
housekeeping sweep, once a run is inactive and the process census shows no
listed process in the Barge root, with a readable working directory for every
listed process, Nucleus unpins by root ID through Barge (treating `NotFound` as
done) on every
release path and evicts the test temp root without waiting for run scratch
reclaim; run scratch keeps its 7-day retention. A root already gone from Barge
(its area or entry is not listed, or its path is missing on disk) still unpins
when its area exists, counts as released, and drops its lease once no trash for
that root remains; legacy restored directories created by earlier versions keep
identity-checked cleanup against `.nucleus-test-temp-root` on release; an
already-unpinned root is evicted normally. When eviction leaves trash for that
root or its outcome is unknown, the lease stays until Barge confirms its area
trash is clear on the registered volume. In the same sweep, Nucleus snapshots the
test-temp lease directory under the same lease lock used by preparation and
recovery, scans `Nucleus test temp` pins in Barge scratch areas, revalidates
under the lease lock before unpinning so a concurrent allocation or recovery is
never unpinned, and unpins any pin whose task is terminal, missing or has no
active lease. A root the same pass held for the census keeps its pin until a
later pass releases it. If a run's recorded Barge root disappears during a run, Nucleus
journals a restartable recovery transition in the lease, allocates and pins a
fresh Barge root (so it receives a Barge root marker, lease and pin, while
retiring the lost root into `discarded`), updates the run's receipt and
`<run scratch>/tmp` symlink, and binds the role's prior assigned path by
symlink to the new root (retaining pending recovery until confirmed discarded
releases are journalled and every assigned-path binding succeeds, and cleaning up
those symlinks on release); a resumed pass finishes an interrupted or failed
alias transition without allocating again, while if the volume or Barge's state
is unavailable it keeps the recorded binding and retries on the next pass rather
than downgrading the run. A launch whose recorded root is gone uses the
run-scratch directory.
Nextest runs at most one release-activation fixture at a time to bound staged
engine binaries on the shared test volume. Nextest names the assigned directory
in `NUCLEUS_TEST_TMPDIR` for test processes, and its setup script publishes the
physical path of that directory as `TMPDIR`, `TMP` and `TEMP`. Oxide manages build temp and hands the caller's temp
to test binaries canonicalised, so the script and the test compare physical
paths and agree whichever wrapper ran them. A failed engine nextest run names
the assigned folder when output indicates ENOSPC or SQLite full, and flags
SQLite I/O errors as possible exhaustion. The diagnostic is evidence to inspect,
not proof that every I/O error was caused by test temp. See
[run test temp](../../../engine/crates/nucleus-service/src/scratch/test_temp.rs)
and [Nextest setup scripts](https://nexte.st/docs/configuration/setup-scripts/).

### PR identity from reports

A worker reports the real open non-draft PR and exact pushed head from its assigned
branch to its assigned base. Finding a branch or PR is evidence of identity.
A readiness report comes from the current worker. On continuation or revision,
keep the existing checkout, source custody and PR. The report may include a
query or anchor on the recorded GitHub PR link. Nucleus uses the recorded URL
and verifies the reported head with GitHub before review. After changes are
requested, or when a check failure returns the task for a rerun, a work report
must name a different pushed head unless it declares `"code_changed": false`
([Spec 070 ruling 76](../specs/070-small-engine.md#rulings)). That includes a
verdict marked `no_code_defect`, whose reviewer found nothing to change in the
code. A declared same head returns to exact-head review. The reviewer reads the
current PR description and receives a fresh copy from the verified head when it
fits.

The declaration is the optional boolean `work.code_changed`. Nucleus keeps
`false`, `true` and omission apart in storage and on retries, and never infers it
from the summary. `true` and omission can't answer with the same head. Nucleus
refuses such a report, and one already stored asks for a revision instead.
`false` doesn't lift the new-head requirement after a conflict, a moved base or a
still-failing check, and never authorizes a merge.

During a CI repair continuation (or a follow-up after a base fix), a worker
that finds a deterministic base-branch failure on `origin/<base>` that its diff
did not cause may report `base_failure` instead of asking the planner. The
report names the broken base commit SHA (`base_head`), a non-empty `summary`
of the failing checks and base cause, and an optional same-repository fix PR
URL (`fix_url`). Nucleus settles the worker run, parks the task in
`base_fix_pending` without occupying a dispatch slot, and polls GitHub for the
published fix: when `fix_url` is set, it waits while that PR remains open and
then waits until `origin/<base>` moves past `base_head`; without `fix_url` (or
if the named fix PR closes unmerged), it waits until `origin/<base>` moves past
`base_head`. Once the published base moves, Nucleus resumes the retained worker
with rebase instructions on the repaired base (including any configured
pre-merge check), and still allows another `base_failure` report if the newer
base remains broken. The run's recorded outcome is `base_failure` with the
report's summary, never a delivered report; history written before that
projection keeps its generic `report` outcome.

A report-only brief (`queue.reportOnly: true`) does not require a lane. With
`queue.reportLane` or a single attached lane, report-only work delivers the
bound lane artifact at the exact key, version and digest (`report_ready` requires
that artifact and enters `ReportReady`), and any verified planner may accept
that exact artifact with `done` on the operator's instruction
([Spec 070 ruling 78](../specs/070-small-engine.md#rulings)). Without a lane,
the run ticket grants no lane read or write access, the worker reports its
findings as text with a required `headline` and `summary` and no `artifact`, and
`report_ready` finishes the task directly as `Done` without entering
`ReportReady` or requiring `done` acceptance (or records the report while held
and applies it to `Done` once the hold is released); the completion notice
sends the task reference, headline (or brief title) and `nucleus report.get <ref>` to the origin planner or project fallback instead of inlining the report body. Ordinary-work `done` uses
no report version under
[Spec 070 ruling 71](../specs/070-small-engine.md#rulings). See
[report-only milestone QA](milestone-qa.md),
[report verification](../../../engine/crates/nucleus-core/src/command.rs) and
[report-only delivery](../../../engine/crates/nucleus-service/src/report_only.rs).

## Review

A reviewer independent of the author verifies the assigned exact head against
the brief using public source, the pinned checkout and required evidence. The
assignment uses the same verified PR revision for its checkout head, PR head and
both verdict examples. The reviewer returns approving or change-requested
findings through its bound report route. A different head needs a fresh view
and verdict. A changes verdict can authorize a worker revision and a profile
climb only once for the matching review. Retained evidence helps the next
review. A missing result or incomplete review creates no approval. Pending
checks are not a finding,
because the merge gate handles them. A changes verdict whose findings all leave
the code as it is sets `no_code_defect`. See the [reviewer protocol](../../../engine/crates/nucleus-service/src/prompt.rs)
and [review decisions](../../../engine/crates/nucleus-core/src/decision.rs).

### Mechanical integration without repeated content review

The engine uses GitHub mergeability and checks at the approved PR head: GitHub's
required checks when the pull request marks any required, or every check
reported on that head when none are marked required. The review stays with that
head while its gating checks settle. A new head invalidates the old result for
merging. There is no Nucleus integration turn. See
[Spec 070 rulings 13 and 69](../specs/070-small-engine.md#rulings) and the
[forge adapter](../../../engine/crates/nucleus-forge/src/lib.rs).

## Merge and closeout

### Merge gates

Merge uses the exact head last reviewed and approved, or exact-head acceptance
recorded by the authorized person. GitHub supplies the expected-head check and
CI check rollup: required checks gate when any are marked required, and every
reported check on that head gates when none are marked required (a pull request
with no reported checks merges).

When a gating GitHub Actions check ends `cancelled` with zero steps run (a
pre-start runner-acquisition failure) and no other gating check has failed or is
still pending (including other jobs in the same workflow run), Nucleus reruns
the failed jobs (`POST /repos/{owner}/{repo}/actions/runs/{run_id}/rerun-failed-jobs`)
up to three times per PR head before waking the worker, waiting 60 seconds
before retrying the same workflow run attempt if GitHub has not yet reflected
the rerun. Dispatch Stop withholds the rerun POST; real failures, cancellations
after steps ran, refused reruns whose readback stays cancelled, and exhausted
rerun budgets return the task to its worker (or ask the operator when no worker
thread exists). See [check rerun tracking](../../../engine/crates/nucleus-store/src/check_rerun.rs).

A project may opt in to **Up-to-date base** in Settings → Projects, optionally
naming a single-line **Pre-merge check** command
([Spec 070 ruling 70](../specs/070-small-engine.md#rulings)). In the final
target check below, Nucleus compares the approved head against the current base
tip through GitHub's compare endpoint (at most once per merge attempt; projects
that have not opted in make no extra call). If the head does not contain the
base tip (`behind` or `diverged`), Nucleus skips the merge write and takes the
existing base-moved recovery path, returning the task to its worker with the
rebase instruction—and naming the project's pre-merge check when configured—so
the worker rebases, runs the check, reports its result and pushes a new head
for fresh exact-head review. Nucleus runs no pre-merge process and holds no
merge turn ([Spec 070 ruling 13](../specs/070-small-engine.md#rulings)).

For the final target check, after its preflight the merge write waits for the
GitHub account and write pacing. It then keeps that account turn while it reads
the PR again, makes the opted-in comparison (a cached proof is reused),
revalidates the gating checks at that head and base (including paged rollups),
and takes the project lock to check the task, project policy, prerequisites
and Dispatch and record the attempt. It releases that lock before the PUT.
The reads and readback also run with the project lock released. Nucleus records
the outcome against the durable attempt even when project policy changes during
the request. It checks the current route before applying readback to the task.
A head-mismatch refusal still retires the refused approval. A changed head, base tip,
base branch or non-ready or unknown gating check state seen by those reads sends
nothing and records no attempt.

GitHub's merge PUT guards only the head SHA (and GitHub's own branch-protection
rules when configured). A check transition, base push or retarget after the
final read, before GitHub handles the PUT, isn't atomic with the PUT, and
Nucleus promises no guarantee beyond the observations GitHub exposes. The
readback verifies the base branch afterwards.

Reviewer verdicts and batch approvals read GitHub with the project lock
released. At POST admission, Nucleus checks the task, project route and planner
authority under that lock and records the durable intent before releasing the
lock to send. Merge and review admission already hold a GitHub account turn,
so both try the project lock without waiting and return stale if a writer has
queued.

Review receipts settle their recorded intent even if settings changed during
the request. Nucleus rechecks the task, route and planner authority before
applying the verdict under the project lock. An uncertain send keeps its
intent, and another attempt first checks GitHub for the original review at the
same head. See [formal PR reviews](../specs/033-formal-pr-reviews.md).

Dispatch Stop withholds the merge PUT and the review POST
([Spec 070 ruling 60](../specs/070-small-engine.md#rulings)). Nucleus reads the
mode after its preflight reads, account wait and write pacing, immediately before
the request leaves, and holds no engine lock while sending. A Stop acknowledged
before that read suppresses the write until the mode permits it; pause and hold
do not. A write already admitted keeps its ordinary readback and unknown-delivery
handling.

A result that might have merged is reconciled
by observing the actual PR and merge commit before any further effect. Keep the
observed head, merge commit and reason with the task's outcome. See
[command authority](../../../engine/crates/nucleus-core/src/command.rs) and
[merge scheduling](../../../engine/crates/nucleus-service/src/pass.rs).

### Lost merge responses

Nucleus records each merge attempt before the PUT leaves: the task, PR, head and
base tip, the count of unanswered attempts and the last attempt time. A write
withheld before sending records nothing. A definite client-error refusal
(excluding 408 Request Timeout and rate-limit deferrals) or a 409 head mismatch
clears the count; HTTP redirects are not followed and stay unanswered like other
unconfirmed responses. A rate-limit reply removes only its own attempt. A positive merge receipt
(merged, with its merge commit) clears the unanswered count and bars further
merge PUTs for that PR and head. Nucleus commits the receipt against the exact
claim before starting the follow-up read. A stale claim or a failed commit ends
that pass without starting the read. Unconfirmed attempts stay unanswered,
including after a restart. Nucleus recovers the effective merge record per task,
canonical PR and exact head so later activity on another head or PR cannot hide
an earlier receipt or attempt record
([Spec 070 ruling 77](../specs/070-small-engine.md#rulings),
[attempt record](../../../engine/crates/nucleus-store/src/merge_attempt.rs)).

Each later pass reads the PR first. Before retiring the checkout or recording
Done, closeout checks its fresh PR read against any durable receipt for that PR
and head, even when an earlier read already confirmed the merge.
Another PUT needs no positive receipt on record, the PR open at the recorded
head and base, every merge gate passing, and 60 seconds since the last attempt.
A new head starts afresh after its own review. A changed base branch follows
its usual handling without a send, as does a closed PR with no positive receipt.

At the same approved PR and head, three unanswered attempts reach the operator
60 seconds after the last attempt even if ordinary reconciliation would return
the task to its worker. Before that limit, a moved base hands off after the
same spacing unless ordinary worker recovery applies. The same precedence
applies before and after merge preflight.

A verified readback showing the PR closed without a merge or naming a different
merge commit reaches the operator with the receipt and the readback as soon as
the discrepancy is observed ([Spec 070 ruling 83](../specs/070-small-engine.md#rulings)).
A contradiction during closeout returns the task to Merging with its approval
and checkout custody intact. An open readback reaches the operator with the
receipt commit and the observed head 60 seconds after the receipt was durably
recorded. Pending checks and unreadable GraphQL check
enrichment still allow open-PR handoffs when REST verifies the recorded head
and base branch. A moved base tip comes from that same REST observation. A
definite disagreement with GraphQL or a rate limit defers the handoff. Any new
merge write still requires ready checks.
**Send merge again** clears only its bound PR, head and question to allow a new
round. **Leave unmerged** parks the task and tells its planner once. A merge
confirmed by readback closes the question. When a receipt exists, the confirming
readback names the same merge commit.

On the operator's instruction, a verified planner may record either answer
through the [planner decision route](service-boundary.md#planner-actions).
The scheduler applies it only to the bound question, with the same PR still
open at the bound head and the corresponding unresolved merge attempt still
on record. Retry authorizes a new round through the usual merge gates.

### Manual merges of Nucleus PRs

Before merging a Nucleus PR by hand, fetch `origin/main` and merge its tip with
the reviewed PR head in a scratch checkout. Then run
`effigy engine:clippy -p <crate> -p <crate>` once on that tree with every
affected Rust crate, as [Validate](../../../AGENTS.md#validate) describes: it
covers the tests `engine:check --tests` used to and adds the lint. Record the
base, head and tested tree. Recheck the base immediately before merging at the
exact head. If the base moved, rebuild the merge result and repeat the checks.

### Owner acceptance

The responsible planner can explicitly accept an observed external merge for
an ordinary brief. A review-entry acceptance belongs to the operator, who may
instruct a verified planner to answer its Inbox decision. Record
the exact observed head and reason. The affected PR remains the task's PR.
See [Spec 070 hard gates](../specs/070-small-engine.md#hard-gates).

### Operator source acceptance

An operator acceptance is tied to the exact observed head and recorded actor.
Native Inbox forms currently record an unattested response because T3 cannot
attest the responder. Workers and reviewers leave operator forms to the
operator. A planner who is instructed to answer uses the audited command. The
scheduler still requires the observed external merge at the bound head. A
decline parks the task and notifies its planner once. Keep decisions
that grant lifecycle authority in the recorded action. See the
[native Inbox owner](../../../engine/crates/nucleus-service/src/native_inbox.rs)
and [Spec 070 rulings 26 and 27](../specs/070-small-engine.md#rulings).

### External merge

An observed external merge supplies forge evidence. The task may close under
its existing exact-head approval, or after the authorized acceptance above.
Observation alone supplies no authorization to close an unreviewed task.
When a revoked run's recorded checkout or scratch folder is already absent,
the local process census still checks live process working directories against
the recorded paths (including deleted working directories). If no process
matches, custody settles and the run is released across every terminal or
stopping phase, including cancelled and externally merged tasks; if a process
matches, the task keeps waiting.

## Durable effects and unknown delivery

Freeze the target, scope and exact command identity before a possible external
send. Reconcile a doubtful outcome against the native receipt, current thread,
forge or worktree. Replay only the same operation identity when the destination
can deduplicate it and the current evidence still authorizes that action. A
revoked reservation can reconcile and settle its delivery. It cannot launch a
fresh turn. A newer run retains its own custody. See the
[scheduler effects](../../../engine/crates/nucleus-service/src/pass.rs),
[native command boundary](../../../engine/crates/nucleus-hosts/src/launch.rs)
and [Spec 070 decisions](../specs/070-small-engine.md#the-decision-table).

### Uncertain creation and explicit exits

A receipt and bounded native read can prove which role launch occurred. Until
that evidence settles, the engine holds the owning reservation. An unresolved
send without a safe replay stays with the task. Its wait and `next` show the
reason and current exit. A role or launch fenced by an owner command can be
replaced only once its custody is settled. The
[Spec 070 fault rules](../specs/070-small-engine.md#faults) own when to retry and
when to ask the planner.

## Cleanup

### Terminal workspace cleanup

Archive a terminal task’s exact idle thread from its synchronized T3 project, worktree and branch binding. Recheck Dispatch and the idle thread at the write. The registered directory may have moved.
The board and Next retain the workspace outcome. Stage Git proof, including
whether a folder is detached, outside the service and shell locks. Recheck
checkout identity and path at the rename while holding Dispatch admission,
the project route and quiet shell evidence. Check descendants in both the live
and archived shell, and fence the archive inventory against the live shell
revision. Bound threads omitted by both views need exact deletion or absence
evidence. One best-effort sweep while all task threads are quiet
stops orphaned process trees rooted in the verified checkout or recorded run
scratch when an executable or absolute argument names the task's own code
there. Nucleus records signal outcomes and leaves shared services running.
A provider app-server starts MCP helpers in a session’s working directory and can
leave them running after the session ends. At terminal closeout, once the held
shell shows every task role and the parent’s children quiet, Nucleus stops a
process when its parent is a provider app-server, its cwd is inside the verified
checkout or the task’s recorded run scratch, and it started in a later second
than the checkout directory was created. A provider app-server is a direct child
of the verified T3 server whose executable is named `codex` and whose first
argument is `app-server`. The helper’s descendants with a cwd in those roots stop
with it. Each signal rechecks identity, parentage and cwd, and task history records
the PID, command, signal and outcome. Nucleus leaves helpers running while a role
is active and protects the app-server and T3. T3 unloads the Codex thread itself when it idles, settles
or archives, and only T3 holds the app-server connection, so the signals cover
what that leaves behind. See
[provider helpers](../../../engine/crates/nucleus-hosts/src/process/orphans/helpers.rs).
For a retained Done code checkout, read the merged PR again and match its
head to the task’s recorded head. An unavailable read leaves the checkout in
place. The task fence spans removal and closeout. Before each checkout move or
Git registration removal, Nucleus checks running Dispatch, the current route
and quiet T3 shell evidence while claiming custody. The shared state and shell
locks are released before volume I/O or child spawn, so a stalled checkout move
or Git removal leaves reads of other tasks available. Stop prevents new claims.
A step claimed before Stop can enter and finish. A registered worktree first
moves to provisional same-volume trash. Git checks the moved files and resolves
HEAD before and after the claim to finalize that move. A clean tree, or one with
only unstaged tracked deletions, can enter recoverable trash at the exact
published head. A stale or unavailable proof returns the tree to its original
path when the retirement guards permit it. An interrupted provisional move
stays outside trash pruning and keeps its registration. A later pass restores it
without overwriting a recreated checkout. Git can remove only an absent
checkout's verified registration.

At the admitted disposal of an owned task checkout, after its processes stop and
while its original path still exists, Nucleus runs
`effigy container retire --worktree --yes --json` if the checkout has a root
`effigy.toml`. The call has a two-minute limit. Nucleus records the outcome in
task history and logs failures. Disposal proceeds after every Effigy outcome.
Once per 24 hours, Nucleus also runs `effigy container retire --dead --yes --json`
from its profile's maintenance directory, with a ten-minute limit. The sweep
covers Effigy stacks machine-wide and logs its result. Both operations require
the installed binary's `container retire --help` to advertise `--worktree`
(Effigy #1420). Without that gate, an older dead-stack sweep could mistake an
unmounted checkout for a deleted one and remove its database.

The tracked-deletion proof claims task custody after reading the committed
ignore rules and holds it from scratch setup through temporary file removal.
Cleanup after a refused move takes a fresh claim and requires the same staging
directory, its ownership marker and an absent move target. The refusal remains
the result if cleanup cannot run.

The task keeps custody until the claimed step settles, including after a volume
deadline. A late call cannot claim a further step. An absent checkout counts as
retired only once Nucleus can rule out a matching Git registration, including
after Git exits. An unreadable backlink or an unresolved parent alias for a
registration with the task checkout's basename leaves retirement pending for
retry. A parent that resolves elsewhere rules out that candidate.
Nucleus rechecks eligibility before recording retirement. The trash is
recoverable for at least one hour after the move into it. Ownership markers
bind the entry name and directory inodes across remounts. Pruning checks the
current device of the trash root, entry and checkout.
The background prune keeps an entry while the process census
lists a process working inside it, and keeps every entry when the census cannot
be read. A census deadline schedules a short retry. A single process with an
unreadable working directory keeps nothing. On macOS the census reads working
directories through the kernel for the live processes in the service's user
account. A targeted follow-up checks paths the first read could not supply,
and an unverified process that departs during the check, including as a
zombie, is dropped instead of blocking custody.
On macOS an explicit missing-vnode diagnostic for a PID's cwd in that
follow-up clears the PID for custody. An unresolved cwd or failed census
still blocks custody, and the board and Next show the PID for a cwd wait.
Pruning removes at most one entry per sweep, oldest first, and yields between
deletion batches. It retries promptly while making progress and backs off while
checkout allocation is active. Entry failures are reported without blocking later
eligible trash; failed entries remain for later retries. Each sweep logs a
count when it skips expired entries that fail ownership verification. When it
reclaims trash, it logs the number of entries removed and the logical bytes of
checkout files unlinked during that sweep, including progress on partial entries.
Allocation admits one checkout per repository and two across the work volume;
other tasks retry shortly. Pruning preserves ownership markers for retry and
reports failures, including any failure to restore a marker.
Retirement defers if the check permit for the process sweep is occupied.
An incomplete process sweep or census does not delay task closeout. At startup,
Nucleus closes open process-census decisions from older engines as superseded
and records why in their history.
An interrupted cleanup whose `.git` file was already unlinked still proves
custody through its matching prunable Git registration. Git-ignored output goes
with the checkout. Modified, added, non-ignored untracked or uncertain contents
retain it. A cancelled task retires a clean or deletion-only checkout once its
HEAD is proved published on an origin branch.

For Cancelled and ordinary Done tasks without a PR, Nucleus checks ancestry
between the original commits with Git replacement objects disabled. A busy
local ancestry check leaves retirement pending until the check permit returns
or the scheduler retry comes due. The forge can prove ancestry when Git lacks
the advertised commit. After either proof, the branch must still advertise
the same tip before Nucleus can retire the checkout.

A detached task directory with files and no Git registration stays in place.
An empty detached directory can enter recoverable trash under the same guards
when it has no unresolved cleanup obligation.
When an observation shows that files remain and safe retirement cannot be
proved, Nucleus records one cleanup obligation in task history, logs it once
for that obligation rather than on every pass, and surfaces it through `next`
and a single planner notice to the responsible planner. When the project has
no eligible planner, Nucleus falls back to the operator through task attention.
Closing a merged task with local changes or a Git lock at the exact merged PR head
records Done and the obligation for that directory in one transaction.
Nucleus rechecks the task, route, Dispatch and checkout evidence before closing.
The retained files and Git registration stay in place.
After unlock, terminal housekeeping can retry retirement. Temporary
failures, including unavailable Git registration reads, stay on automatic
retry. Nucleus records the original directory's inode and birth time at opening
and verifies that the directory is on the current work volume.
An older obligation
without that identity, or a different directory at the same path, requires
inspection by the planner. Nucleus leaves the files in place.

Run `nucleus checkout.cleanup` to list your open obligations and
`nucleus checkout.cleanup REF` to read the checkout location, reason, next
action or recorded resolution. Automatic settlement requires finalized trash
for that exact obligation and directory, plus confirmed Git registration
cleanup. Pruning keeps that proof while the obligation is open, even after
the grace period. After the resolution is recorded in task history, the
ordinary trash rules apply.
The responsible planner can also record the disposition with
`nucleus checkout.dispose REF --reason TEXT --retained-at LOCATION`.
A task has at most one open obligation. `--obligation-id ID` from the read is
optional and refuses the command if that obligation has been replaced. Supply the
location of retained work or pass `--removed` in place of `--retained-at LOCATION` once the files are
removed. The reason explains what happened. The command records the actor and
evidence in task history, and ends automatic cleanup for that disposition.
Deliberately reopening a terminal task lets its next closeout assess the
checkout again. Earlier dispositions remain in task history.
Acknowledging a notice leaves the obligation open.

Archiving the task's project leaves its checkout obligations actionable. Cleanup
prefers the verified, routable origin when eligible, then the eligible claimant
and other verified planners in the task's current project. An origin in an
archived project is ineligible for cleanup in an active destination. When no
responsible planner qualifies for a task, the operator or a verified planner of
an active project can list, read and dispose of the obligation; unattached
controllers and archived-project planners stay refused. The same authority
governs list, detail and disposition, and Nucleus rechecks it when recording a
disposition. See [project removal](service-boundary.md#planner-actions).

The permanent removal transaction blocks on unresolved obligations bound to a
retained merged close. Cleanup findings first opened during ordinary terminal
housekeeping stay in task history and do not block removal.

Already archived, absent and deleted threads count as settled for archival.
Retirement waits while a listed task thread is active or has unknown activity.
See [Spec 070 rulings 34, 58 and 84–86](../specs/070-small-engine.md#rulings)
and [worktree retirement](../../../engine/crates/nucleus-work/src/retire.rs).

### Published source

Observe the exact published branch, PR head or merge commit before destroying
its local source. A report-only run archives its delivered evidence in its
bound lane, or in its recorded text report when it has no lane. Unpublished
changes and uncertain source stay in the checkout.
See [report-only cleanup](../../../engine/crates/nucleus-service/src/report_only.rs).

### Terminal participant liveness

Take native activity and workspace process evidence from the current checkout
and task identities. A failed, incomplete or timed-out probe leaves liveness
unknown. A recorded finish does not by itself excuse checking a potentially
live participant before destructive cleanup.

### Owned-tool evidence

Use bounded process observations for the checkout that a task owns. Refuse a
cleanup that depends on a process probe when the probe cannot establish the
fact. Scope termination to a proven participating run. The
[host process reader](../../../engine/crates/nucleus-hosts/src/process.rs)
and [Spec 070 rulings 11 and 35](../specs/070-small-engine.md#rulings) own this
boundary.

### Archived task threads

Terminal thread archival and checkout retirement stay outstanding until both
settle. A task hold parks archival until release.
The engine reconciles older terminal rows once, reopens housekeeping when a
task changes or its bound T3 thread reopens, and recovers reopened threads from
the synchronized shell after restart. Undelivered completion notices remain
due on their own. Active dispatch and terminal discovery advance and retry
their pages independently.

Housekeeping checks T3's archived shell on the Dispatch retention interval
(default 12 hours). It drains the eligible set in batches of up to 32, oldest
first. Each batch uses one fresh archive listing on a housekeeping tick at
least 30 seconds after the previous claim. The interval starts again after the
final batch. Eligible threads are parents, workers and reviewers recorded for
finished Rust tasks. The archive must be older than the configured retention
(default three days). A live task or origin binding protects the thread.
Dispatch must be running.

Archived-thread retention is independent of unrelated active-thread activity
(Tom, 2026-12-05). The batch listing supplies each target's archive occurrence.
The sweep skips the occurrence if T3's held shell shows that the target
reopened, changed archive occurrence or was removed since the listing.
The sweep makes no per-thread host reads. An uncertain write keeps its
command ID and requires fresh archive evidence before another attempt, up to
three retries.
