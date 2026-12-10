# Spec 075 — Scope-bound milestones and barrier orchestration

Status: active. Approved by Tom on 2026-12-04 and updated on 2026-12-05 and 2026-12-07; simplification ruled on 2026-12-10 (decision 7).
Audience: planners, Board and engine maintainers

## Problem and authority

Lanes run on their own. [Spec 076](076-lane-runways.md) lets each lane move
through its phases and gates without waiting for its siblings, and a
lane closes when its planner records `lane.status done` with a non-empty note
([Spec 076](076-lane-runways.md#lane-completion)). Nothing yet groups
parallel lanes under one named scope, checks their combined result, or brings
the operator to a release decision. A milestone does that.

A milestone owns its membership, its barrier attempts, the QA and release
sequence, and its wakeups. It does not own lane execution (Spec 076), planning
records ([Spec 026](026-planning-records.md)), operator decisions
([Spec 032](032-operator-decisions.md)), task admission and engine authority
([Spec 070](070-small-engine.md)), MCP authority ([Spec 072](072-mcp-server.md))
or the QA record ([milestone-qa.md](../contracts/milestone-qa.md)). Where a fact
has an owner, this spec links to it and stores only what the milestone needs.

## Settled decisions

Rulings by Tom, 2026-12-04:

1. **Scope, not time.** A milestone is a named scope inside one project, such as
   `v0.3.0 Release` or `Round 10 Milestone QA`. Its `targetKind` is
   `milestone_qa` or `release`. It closes when its member lanes
   are complete and its barrier settles. Dates never close it.
2. **No mid-milestone synchronisation.** Member lanes run their own phases and
   gates, so a fast lane never waits for a slow sibling. Cross-lane
   technical coupling stays at admission, as planner-added task `dependsOn`
   ([Spec 076](076-lane-runways.md)).
   The milestone schema does not encode it.
3. **Membership is durable and fenced.** Lanes join and leave under an expected
   revision. A lane belongs to at most one unsettled milestone.
4. **The barrier starts QA and release readiness.** Once the membership
   and completion rules are met, one transaction starts the barrier and records
   a durable `milestone_barrier_ready` wakeup. QA pins `origin/main`. A release
   needs green QA and explicit operator approval.
5. **One rule set across CLI, HTTP, MCP and the Board.** Each surface reads and
   writes the same records.

Ruling by Tom, 2026-12-05:

6. **Planner-thread release readiness (no Inbox decision cards).**
   Milestone `release` readiness and next-milestone
   proposals wake the **project's planner thread** for direct operator–planner
   conversation rather than creating 1-click Board/T3 Inbox `planning_decisions`
   cards. Explicit operator approval in conversation (recorded via
   `milestone.close` / release confirmation) is still required before closing a
   milestone or running any release mutation. (The former `checkpoint` target kind
   was removed on 2026-12-07; lane `decision` gates cover mid-lane checkpoints.)

Ruling by Tom, 2026-12-10 (red-pen review, "Simplify"):

7. **Simplify milestones.** No live milestone rows existed five days after
   approval, while planners filed milestone QA by hand. Keep a named scope over
   member lanes, automatic dispatch of milestone QA pinned to `origin/main` once
   every member is complete, and release closing only on recorded operator
   approval through `milestone.close`. Remove the per-attempt barrier table and
   its retirement causes and `stale_attempt` fencing (the QA task is the
   attempt), the milestone wakeup table (use the planner tell and attention
   digest), milestone write receipts (revision fencing covers retries), the
   stored copy of the QA result (link the QA task), and the separate `check_in`
   status. Sections below that describe the removed parts are superseded by
   this ruling until the simplification lands and rewrites them.

## Durable model

The logical schema follows the runway tables in [Spec 076](076-lane-runways.md):
opaque text IDs, Unix millisecond times, validated JSON and restricted foreign
keys. A milestone's `revision` is monotonic. Every write bumps it, including
engine transitions.

| Table | Columns and constraints |
| --- | --- |
| `milestones` | `project_id`, `id`, `revision`, `title` (nonempty), `scope`, `target_kind` (`milestone_qa` or `release`), `report_lane_key` (required; a lane of the project that holds the QA record), `status` (`open`, `qa`, `qa_failed`, `check_in`, `settled`, `cancelled`), `outcome` (null until settled: `passed`, `release_approved`, `held` or `cancelled`), actor and timestamps. Primary key `(project_id, id)`. `settled` and `cancelled` are terminal. |
| `milestone_lanes` | `project_id`, `milestone_id`, `lane_key`, `state` (`active` or `ended`), `added_revision`, `added_by`, `added_at`, `ended_at`, `ended_reason` (`removed`, `settled` or `cancelled`), `ended_by` and `reason`. Foreign keys to `milestones` and to the project's lane. A partial unique index on `(project_id, lane_key)` where `state = 'active'`. |
| `milestone_barriers` | `project_id`, `milestone_id`, `attempt` (1, 2, … per milestone), `state` (`running`, `closed` or `retired`), `phase` (`qa` or `check_in`), `pin_sha` (set once, fixed for the attempt), `qa_task_id` (unique when set), `verdict` (`pass`, `fail` or `incomplete`; null until accepted), `verdict_artifact` (lane key, version and digest), `qa_result_json` (validated JSON storing slices, faults and `nextAction`), `cause` (`fail`, `incomplete`, `pin_mismatch`, `qa_cancelled`, `redirected`, `passed`, `release_approved`, `held`), `retired_cause` (`member_reopened` or `member_dropped`), and timestamps. Primary key `(project_id, milestone_id, attempt)`. A partial unique index allows one `running` attempt per milestone. |
| `milestone_wakeups` | `id` (primary key), `project_id`, `milestone_id`, `attempt`, `transition`, `cause_key` unique with `(project_id, milestone_id, attempt, transition)`, `payload` (validated JSON), `created_at`, `settled_at` and `acknowledged_by`. |

Wakeup transitions are `milestone_barrier_ready`, `milestone_qa_reported`,
`milestone_qa_failed`, `milestone_checkin_raised`, `milestone_redirected`,
`milestone_attempt_retired` and `milestone_settled`.

Reuse, not duplication:

- Lane completion is the `planning_lanes` status described by
  [Spec 076](076-lane-runways.md#lane-completion). Runway state is Spec 076's.
- Release Readiness check-ins use the milestone's
  `check_in` state and `milestone_wakeups` delivered to the project's planner
  thread for operator–planner conversation (no `planning_decisions` card is
  created). Once the operator confirms in conversation, the planner records the
  outcome via `milestone.close` in a single revision-fenced transaction.
- The QA task, its lane document and its admission are Spec 070's and
  [milestone-qa.md](../contracts/milestone-qa.md)'s.
- Every milestone write appends to the project's planning history with actor,
  time and reason.

## Membership rules

1. A lane has at most one active membership per project. Adding a lane that is
   active in another milestone is refused with `membership_conflict`, naming the
   owning milestone. Settling or cancelling a milestone ends its memberships in
   the same transaction, so the lane can join the next one.
2. A lane may join only while its status is `open` or `done`. A `dropped` lane is
   refused.
3. Create an `open` milestone and its initial member lanes in one transaction.
   Membership writes require `open` and refuse with the current revision once
   QA or check-in starts. The barrier evaluates immediately in the same
   transaction whenever a milestone is created, its membership changes, a
   member reaches `done`, or a done member's runway finishes (there is no
   settle timer). (Tom, 2026-12-07.)
4. Removing a lane requires a reason. Removing a `dropped` member is how the
   planner clears the barrier.
5. A `dropped` member stays visible as abandoned and blocks the barrier until it
   is removed. It never counts as complete.
6. A barrier needs at least one active member.
7. Membership ends by removal, settlement or cancellation. A retired or
   redirected attempt keeps its members. Grouping lanes again after settlement
   or cancellation takes a new milestone.

### Member completion

A member is complete when its lane status is `done`. For a lane with a runway,
every runway item must also be `done`, so a lane with an open phase or gate is
not complete. Spec 076 says a finished runway alone is not the durable fact, so
`done` remains the authority and the runway check only guards against closing a
lane with work still in it.

### Evaluation and retirement

Member status, runway and membership changes are evaluated in the same
transaction as the write. Migrating an old `draft` milestone opens it and
preserves its members without starting a barrier.

- Creating a milestone, changing its membership, a member becoming `done`, or a
  done member's runway finishing while the milestone is `open` starts a QA
  barrier in that same transaction if every active member is complete.
- A member leaving `done` (to `open` or `dropped`) while the milestone is `qa` or
  `check_in` retires the running attempt in that transaction. It sets the
  attempt's `state` to `retired` with `retired_cause` `member_reopened` or
  `member_dropped`, settles any pending running wakeups for that attempt, moves
  the milestone to `open`, bumps the revision and writes
  `milestone_attempt_retired`. Memberships stay. A later completion of every
  member starts a new attempt.
- A member returning to `open` after failed QA returns the milestone to `open`
  and keeps its failed attempt for inspection. Completing the member again can
  start a fresh attempt.
- The wake digest for a drained member lane names the milestone. When every
  other member is complete, it says which barrier `lane.status done` starts.

Every check on a running attempt reads its `state` and the milestone's current
attempt inside the same transaction. A verdict, answer or check-in for a retired
attempt, or any attempt that is not the current running one, fails with
`stale_attempt`. It has no side effect, and the response carries the current
revision. A QA record accepted after retirement stays in the lane document as
history with no verdict effect.

## Status and barrier

| From | Event | To |
| --- | --- | --- |
| New milestone | `milestone.add` with its initial lanes | `open` (or `qa` immediately if all initial members are already complete) |
| `open` | A membership edit, member reaching `done`, or done member's runway finishing leaves all active members complete | `qa`; new running attempt and planner wakeup |
| `open` or `qa_failed` | `milestone.cancel` | `cancelled`; memberships ended; `milestone_settled` wakeup |
| `qa` | Accepted `pass`; `milestone_qa` | `settled` (`passed`); attempt `closed`; `milestone_settled` wakeup |
| `qa` | Accepted `pass`; `release` | `check_in` (Release Readiness), same attempt; `milestone_checkin_raised` wakeup |
| `qa` | Accepted `fail` or `incomplete`, `pin_mismatch`, or QA cancelled | `qa_failed`; attempt `closed` with its cause; `milestone_qa_failed` wakeup |
| `qa` | Member leaves `done` | `open`; attempt `retired` |
| `qa_failed` | A member returns to `open` | `open`; failed attempt retained |
| `check_in` | `milestone.close`: `release_approved` | `settled` (`release_approved`); attempt `closed`; `milestone_settled` wakeup |
| `check_in` | `milestone.close`: `held` | `settled` (`held`); attempt `closed`; `milestone_settled` wakeup |
| `check_in` | `milestone.close`: `redirected` | `open`; attempt `closed` with cause `redirected`; `milestone_redirected` wakeup |
| `check_in` | Member leaves `done` | `open`; attempt `retired` |

Cancel is available from `open` and `qa_failed`. To cancel during QA, cancel the
QA task and wait for `qa_failed`. At check-in, consult the operator and record
`held` via `milestone.close`. Settled and cancelled are terminal.

A barrier transaction runs in one SQLite transaction. It checks the milestone's
status and the revision it read, and that its members are all complete and at
least one is active. It inserts the next attempt with its `phase`, moves the
status, writes the `milestone_barrier_ready` wakeup and bumps the revision. No
`planning_decisions` row is inserted for a check-in. Commit those together.

Outward effects run after the commit, with intent recorded first. They apply
to `qa`-phase attempts.

- **QA admission.** Fetch `origin/main` and record it as the attempt's `pin_sha`.
  Admit a report-only task pinned there (`task.add --planning-commit`, per
  [milestone-qa.md](../contracts/milestone-qa.md)), with `queue.reportOnly` and
  `queue.reportLane` set to the milestone's report lane. The admission key is
  `milestone:<project>:<id>:<attempt>`, scoped to the milestone's project. Store
  the returned `qa_task_id`. An uncertain admission is read back by that project
  and key before any retry, following the
  [no-blind-retry rule](../contracts/orchestration.md#durable-effects-and-unknown-delivery).
- **Reconciliation.** On start and after lane, milestone or decision events,
  derive missing work from durable state. A running `qa`-phase attempt with no
  `pin_sha` or `qa_task_id` gets its admission, and a running attempt with no
  wakeup gets one. Reconciliation completes the intent of an attempt that
  already exists. QA admission applies only to the QA
  phase. Cause keys make all of this idempotent.

## Verdict and QA failure

- A QA task reaching `report_ready` writes `milestone_qa_reported`. It does not
  change status.
- The verdict counts only when the record is accepted (`nucleus done`, per
  milestone-qa.md) while its attempt is the running one and the milestone is
  `qa`. Acceptance commits the verdict, the artifact, the status change and the
  wakeup together.
- The verdict is honoured only when the artifact's SHA equals the attempt's
  `pin_sha`. A mismatch becomes `incomplete` with cause `pin_mismatch`.
- A QA task that reaches `cancelled` before acceptance becomes `incomplete` with
  cause `qa_cancelled`. No failed or cancelled run ever settles a milestone.
- milestone-qa.md gains a machine-readable `verdict` line (`pass`, `fail` or
  `incomplete`) and a `slices` block. Each slice carries its selector, run key,
  exit code, test counts, retained log reference and a `failing` flag. Faults are
  listed separately. Cut 2 owns that change, in the same PR as the reader.

### Failure payload and repair handoff

Every non-pass outcome writes `milestone_qa_failed` in the acceptance or
cancellation transaction, so the evidence is durable before anyone reads it. Its
payload holds:

- `attempt`, `pinSha`, `qaTaskId`, `verdict` and `cause`;
- `artifact` (`laneKey`, `version`, `digest`) when the record exists, and absent
  for `qa_cancelled`;
- `slices`, copied from the accepted record, with `failing` marked. Each entry
  carries the run key, exit code, counts and log reference;
- `faults`, the execution and cleanup faults the record names separately;
- `nextAction`: `file_repairs` for `fail` where the failing slices show a product
  or test regression at the pinned SHA (milestone-qa.md's proof rule), or
  `reopen` for `incomplete`, `pin_mismatch`, `qa_cancelled` and fault-only runs.

The planner receives the wakeup and files repair leads for proven regressions.
Use `lane.status open` on a member to return the milestone to `open`. The planner
can then add repair lanes and complete the work or close the reopened lane
again to rerun QA with the same scope. The Plan banner and attention list show
the failed attempt and its evidence.

## Check-ins, settlement and redirect

Per Tom's 2026-12-05 ruling, `release` readiness wakes
the **project's planner thread** for direct operator–planner conversation (no
1-click Board/T3 Inbox `planning_decisions` cards). Explicit operator approval in
conversation is required before the planner records the closing outcome via
`milestone.close`:

- **Release Readiness** (`release`, after green QA): the wakeup names the pinned
  SHA, QA verdict/artifact, member outcomes, open papercuts and `next`-horizon
  lanes. After consulting the operator, the planner runs `milestone.close` with
  `release_approved` (to approve release at that SHA), `held`, or `redirected`
  (with a nonblank reason). Approval lets the planner run the release pipeline
  at that SHA on the operator's instruction
  ([Spec 070 ruling 78](070-small-engine.md#rulings)). It does not replace
  Effigy's publish checkpoint, which stays the single approval to tag and publish
  ([ruling 73](070-small-engine.md#rulings)). Nucleus never runs or publishes a
  release itself.

One rule covers every outcome:

- **Every settlement wakes the planner.** `passed` (QA pass for `milestone_qa`),
  `release_approved`, `held` and `cancelled` each end the memberships,
  set the outcome and write `milestone_settled` in the same transaction as the
  QA acceptance, `milestone.close` or cancellation. The payload gives the
  results: member lanes and their final status, the QA pin and verdict, open
  papercuts, the lanes in the plan's `next` horizon, and the outcome with any
  reason. The planner proposes the next milestone. Nothing creates one
  automatically.
- **Redirect** (`milestone.close` with `redirected`) returns the milestone to
  `open`, closes the attempt and writes `milestone_redirected` with the
  operator's direction. The planner can revise membership or reopen a member
  for follow-up work. Only a later membership edit, completion or runway drain
  starts a new attempt.
- A retired attempt writes `milestone_attempt_retired` to the planner with the
  member that caused it.

## Delivery and attention

Wakeups use the planner routes in [Spec 070](070-small-engine.md#rulings)
(rulings 14 and 55). They queue behind the planner's current turn and never
steer a running turn. An uncertain send keeps its cause key and is not blindly
repeated. Unresolved milestone wakeups appear in `milestone.get` and MCP
`attention_list` under `milestoneWakeups`. Membership edits, member status
changes and milestone transitions settle the wakeups they act on. A terminal
settlement notice settles on confirmed delivery. An unavailable route keeps
the wakeup discoverable.

## Surfaces

| Operation | CLI | HTTP | MCP |
| --- | --- | --- | --- |
| Read | `milestone.list PROJECT`, `milestone.get PROJECT ID` | `GET /v1/projects/{project}/milestones[/{id}]` | `milestone_list`, `milestone_get` |
| Create | `milestone.add [PROJECT]` (JSON on stdin with `requestId` or `--request-id`, and a `lanes` array or `--lanes a,b,c`) | `POST /v1/projects/{project}/milestones` | `milestone_add` |
| Add lane | `milestone.lanes add [PROJECT] ID REVISION LANE` | `POST .../milestones/{id}/lanes` with `revision` and `lane` | `milestone_lanes` with `action: add` |
| Remove lane | `milestone.lanes remove [PROJECT] ID REVISION LANE --reason TEXT` | `DELETE .../milestones/{id}/lanes/{lane}` with `revision` and `reason` | `milestone_lanes` with `action: remove` |
| Cancel | `milestone.cancel [PROJECT] ID REVISION --reason TEXT` | `POST .../milestones/{id}/cancel` | `milestone_cancel` |
| Close / resolve check-in | `milestone.close PROJECT ID REVISION --outcome OUTCOME --reason TEXT [--relayed QUOTE]` | `POST .../milestones/{id}/close` with `revision`, `outcome`, `reason` | `milestone_close` |

The retired edit, activate, reopen, individual lane and wakeup commands were
removed in quality round 3 (2026-12-07), after their one-release pointer period.

Authority: any verified controller that names the project may use these verbs
([ruling 65](070-small-engine.md#rulings)). Planners record Release Readiness
resolutions via `milestone.close` only after explicit
operator approval in the planner-thread conversation. Explicit `outcome` is
required (`release_approved`, `held`, `redirected`). No Board/T3 Inbox
`planning_decisions` card is created for Release Readiness.

Concurrency: every write to an existing milestone carries the expected `revision`. A mismatch
fails with the current revision and writes nothing. Engine transitions read and
check the revision and attempt state inside their own transaction. After a lost
response, read the milestone before retrying. A repeated write returns its
recorded result. Writes return the new revision and a durable receipt.

Confirmed project removal deletes that project's milestone rows along with its
other planning records, as Spec 076 does for runways. Archive keeps them
([ruling 75](070-small-engine.md#rulings)).

## Board

- **Planning Roadmap:** member lanes sit under the milestone name, with a count
  such as `3 of 5 lanes done` and the current wait. Lanes outside a milestone
  stay ungrouped.
- **Project view, Plan tab:** one banner above the lane list for the unsettled
  milestone. It shows the title, target, progress and current wait: the lanes
  still open, QA at its pin, the failed-QA evidence, or the check-in. A dropped
  member remains visible for planner follow-up. No new tab.
- **Board Inbox:** no 1-click `planning_decisions` cards are created for milestone
  check-ins or Release Readiness; those conversations happen in the project's
  planner thread.
- Follow the board's label rules: one noun per control, explanations in popovers,
  nothing new in the board header. Check the dark theme in the installed board
  after the roll.

## Acceptance

- A milestone never closes on a date. It settles only through the barrier or its
  check-in.
- A lane joins one unsettled milestone. A conflicting add is refused with its
  owner named. A stale revision fails and reports the current one.
- A member counts as complete only when its lane is `done`. A dropped member
  blocks the barrier until removed.
- Reopening a member during `qa` or `check_in` retires that attempt in the same
  transaction. Its later verdict or answer fails with `stale_attempt` and changes
  nothing.
- Creation and membership edits start the QA barrier immediately when all active
  members are complete. Redirecting opens the milestone without starting a new
  barrier until a later input change.
- One barrier fires once per attempt, in one transaction with its wakeup.
  Restarts and duplicate lane events produce one attempt, one QA task per attempt
  and one wakeup per cause.
- A verdict counts only when accepted at the attempt's pinned SHA while the
  attempt is running. A failed, cancelled or mismatched QA never settles a
  milestone, and it always leaves a durable `milestone_qa_failed` payload.
- Release Readiness wakes the project's planner thread
  without creating `planning_decisions` Inbox cards. A release never runs or
  publishes without explicit operator approval recorded via `milestone.close`,
  and approval does not skip Effigy's publish checkpoint.
- The MCP `attention_list` shows unresolved `milestoneWakeups`. Acting on the
  milestone clears the wakeups that prompted the action.
- Every settlement, whatever its outcome, wakes the planner with the results,
  open papercuts and next lanes.

## Interpretations for review

These are choices this spec makes where the settled decisions leave room. Each
can be changed by a ruling.

- Member completion uses the lane `done` status, not runway end alone. This
  follows Spec 076's durable fact.
- A dropped member blocks until removed. It is never counted as complete or
  silently dropped.
- A verdict counts on acceptance, not on report-ready.
- Release Readiness approval comes before Effigy's publish checkpoint and does
  not replace it.
- A lane belongs to at most one unsettled milestone.
- Settled and cancelled milestones are terminal. Their lanes are never regrouped
  into the same milestone.
