# Spec 075 — Scope-bound milestones and barrier orchestration

Status: approved design (Tom, 2026-12-04; updated 2026-12-05); Cuts 1–3 built; amended 2026-12-07 (see "Runway amendment")
Audience: planners, Board and engine maintainers

## Problem and authority

Lanes run on their own. [Spec 074](074-lane-sequencing.md) lets each lane move
through its stages and checkpoints without waiting for its siblings, and a
lane closes when its planner records `lane.status` `done`
([Spec 041](041-planning-roadmap.md#lane-close-out)). Nothing yet groups
parallel lanes under one named scope, checks their combined result, or brings
the operator to a release decision. A milestone does that.

A milestone owns its membership, its barrier attempts, the QA and release
sequence, and its wakeups. It does not own lane execution (Spec 074), planning
records ([Spec 026](026-planning-records.md)), operator decisions
([Spec 032](032-operator-decisions.md)), task admission and engine authority
([Spec 070](070-small-engine.md)), MCP authority ([Spec 072](072-mcp-server.md))
or the QA record ([milestone-qa.md](../contracts/milestone-qa.md)). Where a fact
has an owner, this spec links to it and stores only what the milestone needs.

## Settled decisions

Rulings by Tom, 2026-12-04:

1. **Scope, not time.** A milestone is a named scope inside one project, such as
   `v0.3.0 Release` or `Round 10 Milestone QA`. Its `targetKind` is
   `milestone_qa`, `release` or `checkpoint`. It closes when its member lanes
   are complete and its barrier settles. Dates never close it.
2. **No mid-milestone synchronisation.** Member lanes run their own stages and
   checkpoints, so a fast lane never waits for a slow sibling. Cross-lane
   technical coupling stays at promotion, as planner-added task `dependsOn`
   during stage assessment ([Spec 074](074-lane-sequencing.md#assessment-and-drift)).
   The milestone schema does not encode it.
3. **Membership is durable and fenced.** Lanes join and leave under an expected
   revision. A lane belongs to at most one unsettled milestone.
4. **The barrier starts QA, release or a check-in.** When every member is
   complete, one transaction starts the barrier and records a durable
   `milestone_barrier_ready` wakeup. QA pins `origin/main`. A release needs
   green QA and an explicit operator approval.
5. **One rule set across CLI, HTTP, MCP and the Board.** Each surface reads and
   writes the same records.

Ruling by Tom, 2026-12-05:

6. **Planner-thread check-ins and release readiness (no Inbox decision cards).**
   Milestone `release` readiness, `checkpoint` handoffs, and next-milestone
   proposals wake the **project's planner thread** for direct operator–planner
   conversation rather than creating 1-click Board/T3 Inbox `planning_decisions`
   cards. Explicit operator approval in conversation (recorded via
   `milestone.close` / release confirmation) is still required before closing a
   milestone or running any release mutation.

## Runway amendment (Tom, 2026-12-07)

Tom approved fitting milestones into the [Spec 076](076-lane-runways.md) runway
workflow with less ceremony ("Perfect - hand that over"). Once that cut lands,
the following replace the parts of this spec they contradict:

- **No `draft` state.** `milestone.add` creates an `open` milestone and takes
  its full lane list in one call. Lanes can be added or removed while it is
  `open`. Membership locks once `qa` or `check_in` starts. A redirect from
  `check_in` returns to `open`. `milestone.activate`, `milestone.reopen` and
  `milestone.edit`'s draft-only limit retire.
- **No partial-scope barrier.** A membership change never starts a barrier by
  itself. When an add or remove leaves every member `done`, the barrier starts
  after a 60-second settle, so a burst of edits settles first. A member
  reaching `done` starts it as before. This replaces membership rule 3 and the
  activation rows of the transition table.
- **Six verbs:** `milestone.list`, `milestone.get`, `milestone.add`,
  `milestone.lanes` (add or remove lanes, with a reason for removal),
  `milestone.close` and `milestone.cancel`. Milestone wakeups settle when the
  planner acts on the milestone, as runway wakes do, so
  `milestone.wakeup.acknowledge` retires.
- **Runway link.** When a lane's runway drains and the lane belongs to a
  milestone, the wake digest says so, for example "last open lane in milestone
  v0.4; `lane.status done` starts Milestone QA".
- Member completion stays the lane's `done` status. Spec 076 replaces Spec 074
  as the source of lane execution state.

## Durable model

The logical schema follows [Spec 074](074-lane-sequencing.md#durable-model):
opaque text IDs, Unix millisecond times, validated JSON and restricted foreign
keys. A milestone's `revision` is monotonic. Every write bumps it, including
engine transitions.

| Table | Columns and constraints |
| --- | --- |
| `milestones` | `project_id`, `id`, `revision`, `title` (nonempty), `scope`, `target_kind` (`milestone_qa`, `release`, `checkpoint`), `report_lane_key` (required for `milestone_qa` and `release`; a lane of the project that holds the QA record), `status` (`draft`, `open`, `qa`, `qa_failed`, `check_in`, `settled`, `cancelled`), `outcome` (null until settled: `passed`, `release_approved`, `checked`, `held` or `cancelled`), actor and timestamps. Primary key `(project_id, id)`. `settled` and `cancelled` are terminal. |
| `milestone_lanes` | `project_id`, `milestone_id`, `lane_key`, `state` (`active` or `ended`), `added_revision`, `added_by`, `added_at`, `ended_at`, `ended_reason` (`removed`, `settled` or `cancelled`), `ended_by` and `reason`. Foreign keys to `milestones` and to the project's lane. A partial unique index on `(project_id, lane_key)` where `state = 'active'`. |
| `milestone_barriers` | `project_id`, `milestone_id`, `attempt` (1, 2, … per milestone), `state` (`running`, `closed` or `retired`), `phase` (`qa` or `check_in`), `pin_sha` (set once, fixed for the attempt), `qa_task_id` (unique when set), `verdict` (`pass`, `fail` or `incomplete`; null until accepted), `verdict_artifact` (lane key, version and digest), `qa_result_json` (validated JSON storing slices, faults and `nextAction`), `cause` (`fail`, `incomplete`, `pin_mismatch`, `qa_cancelled`, `redirected`, `passed`, `release_approved`, `checked`, `held`), `retired_cause` (`member_reopened` or `member_dropped`), and timestamps. Primary key `(project_id, milestone_id, attempt)`. A partial unique index allows one `running` attempt per milestone. |
| `milestone_wakeups` | `id` (primary key), `project_id`, `milestone_id`, `attempt`, `transition`, `cause_key` unique with `(project_id, milestone_id, attempt, transition)`, `payload` (validated JSON), `created_at`, `settled_at` and `acknowledged_by`. |

Wakeup transitions are `milestone_barrier_ready`, `milestone_qa_reported`,
`milestone_qa_failed`, `milestone_checkin_raised`, `milestone_redirected`,
`milestone_attempt_retired` and `milestone_settled`.

Reuse, not duplication:

- Lane completion is the `planning_lanes` status, which Spec 041 and Spec 074
  own. Sequence state is Spec 074's.
- Check-ins (`release` readiness and `checkpoint` handoffs) use the milestone's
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
3. Membership writes need `status = draft`. Any other state refuses them with the
   current revision. Scope is assembled in `draft`, so no barrier can see a
   partial scope. Reopening returns a milestone to `draft`.
4. Removing a lane requires a reason. Removing a `dropped` member is how the
   planner clears the barrier.
5. A `dropped` member stays visible as abandoned and blocks the barrier until it
   is removed. It never counts as complete.
6. A barrier needs at least one active member.
7. Membership ends only by removal (which needs `draft`), settling or cancelling.
   Reopening never releases a member. Settled and cancelled milestones are
   terminal: they never reopen, and their lanes never reattach. Grouping those
   lanes again takes a new milestone.

### Member completion

A member is complete when its lane status is `done`. For a sequenced lane, the
sequence must also have no `pending`, `active` or `halted` step and no checkpoint
waiting for an answer. Spec 074 says a completed sequence alone is not the
durable fact, so `done` remains the authority and the sequence check only guards
against closing a lane with work still in it.

### Evaluation and retirement

Member status changes and activation are evaluated inside their own store
transaction. Membership writes are not evaluated, because they happen only in
`draft`.

- A member becoming `done` while the milestone is `open` starts a barrier, if
  every member is then complete.
- A member leaving `done` (to `open` or `dropped`) while the milestone is `qa` or
  `check_in` retires the running attempt in that transaction. It sets the
  attempt's `state` to `retired` with `retired_cause` `member_reopened` or
  `member_dropped`, settles any pending running wakeups for that attempt, moves
  the milestone to `open`, bumps the revision and writes
  `milestone_attempt_retired`. Memberships stay. A later completion of every
  member starts a new attempt.
- A member leaving `done` while the milestone is `open` changes nothing else.
- Activation (`draft` to `open`) starts a barrier at once if every member is
  complete. Otherwise the milestone waits in `open`.

Every check on a running attempt reads its `state` and the milestone's current
attempt inside the same transaction. A verdict, answer or check-in for a retired
attempt, or any attempt that is not the current running one, fails with
`stale_attempt`. It has no side effect, and the response carries the current
revision. A QA record accepted after retirement stays in the lane document as
history with no verdict effect.

## Status and barrier

| From | Event | To |
| --- | --- | --- |
| `draft` | `milestone.activate`; members incomplete | `open` |
| `draft` | `milestone.activate`; every member complete; `milestone_qa` or `release` | `qa`, with a new running attempt that pins `origin/main` |
| `draft` | `milestone.activate`; every member complete; `checkpoint` | `check_in`, with a new running attempt and planner-thread wakeup |
| `open` | A member becomes `done` and every member is then complete | `qa` or `check_in`, as above |
| `open` | `milestone.reopen` | `draft`; no attempt exists |
| `draft`, `open` or `qa_failed` | `milestone.cancel` | `cancelled`; memberships ended; `milestone_settled` wakeup |
| `qa` | Accepted `pass`; `milestone_qa` | `settled` (`passed`); attempt `closed`; `milestone_settled` wakeup |
| `qa` | Accepted `pass`; `release` | `check_in` (Release Readiness), same attempt; `milestone_checkin_raised` wakeup |
| `qa` | Accepted `fail` or `incomplete`, `pin_mismatch`, or QA cancelled | `qa_failed`; attempt `closed` with its cause; `milestone_qa_failed` wakeup |
| `qa` | Member leaves `done` | `open`; attempt `retired` |
| `qa_failed` | `milestone.reopen` | `draft`; no attempt change |
| `check_in` | `milestone.close`: `release_approved` or `checked` | `settled` (`release_approved` or `checked`); attempt `closed`; `milestone_settled` wakeup |
| `check_in` | `milestone.close`: `held` | `settled` (`held`); attempt `closed`; `milestone_settled` wakeup |
| `check_in` | `milestone.close`: `redirected` | `draft`; attempt `closed` with cause `redirected`; `milestone_redirected` wakeup |
| `check_in` | Member leaves `done` | `open`; attempt `retired` |

Cancel is refused from `qa` and `check_in`. From `qa`, the planner cancels the QA
task, which leads to `qa_failed` and then reopen and cancel. From `check_in`, the
planner records `held` via `milestone.close` after consulting the operator. Settled
and cancelled are terminal.

Activation is the only explicit way to start an attempt from `draft`. A member
completing in `open` is the only event that starts one from `open`. Membership
edits never start one. Every route therefore sees a complete, intended scope.

A barrier transaction runs in one SQLite transaction. It checks the milestone's
status and the revision it read, and that its members are all complete and at
least one is active. It inserts the next attempt with its `phase`, moves the
status, writes the `milestone_barrier_ready` wakeup and bumps the revision. No
`planning_decisions` row is inserted for a check-in. Commit those together.

Outward effects run after the commit, with intent recorded first. They apply
only to a `qa`-phase attempt. A checkpoint attempt has no pin and no QA task.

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
  already exists. It never starts a new attempt, and it never admits QA for a
  `check_in`-phase attempt. Cause keys make all of this idempotent.

## Verdict and QA failure

- A QA task reaching `report_ready` writes `milestone_qa_reported`. It does not
  change status.
- The verdict counts only when the record is accepted (`nucleus complete`, per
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

The planner receives the wakeup and files repair leads only for the proven
regressions. It reopens to `draft`, adds any repair lanes and completes them, then
activates the milestone. A rerun with no scope change is a reopen followed by an
activation, with no membership edit. The operator sees the same evidence in the Plan banner and the attention list. It is
not a decision and takes no answer.

## Check-ins, settlement and redirect

Per Tom's 2026-12-05 ruling, `release` readiness and `checkpoint` check-ins wake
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
- **Milestone Check-in** (`checkpoint`): the wakeup summarises members, open
  papercuts and `next`-horizon lanes. After consulting the operator, the planner
  runs `milestone.close` with `checked` (continue), `held`, or `redirected`
  (with a nonblank reason).

One rule covers every outcome:

- **Every settlement wakes the planner.** `passed` (QA pass for `milestone_qa`),
  `release_approved`, `checked`, `held` and `cancelled` each end the memberships,
  set the outcome and write `milestone_settled` in the same transaction as the
  QA acceptance, `milestone.close` or cancellation. The payload gives the
  results: member lanes and their final status, the QA pin and verdict, open
  papercuts, the lanes in the plan's `next` horizon, and the outcome with any
  reason. The planner proposes the next milestone. Nothing creates one
  automatically.
- **Redirect** (`milestone.close` with `redirected`) moves the milestone to
  `draft`, closes the barrier attempt and writes `milestone_redirected` with the
  operator's direction. Redirect itself authorises nothing. The planner revises
  scope in `draft` and activates it. Activation is the only point at which the
  redirected attempt starts, so a redirect with no scope change re-runs the same
  barrier only when the planner activates.
- A retired attempt writes `milestone_attempt_retired` to the planner with the
  member that caused it.

## Delivery and attention

Wakeups use the planner routes in [Spec 070](070-small-engine.md#rulings)
(rulings 14 and 55). They queue behind the planner's current turn and never
steer a running turn. An uncertain send keeps its cause key and is not blindly
repeated. Unresolved milestone wakeups appear in MCP `attention_list` as
`milestoneWakeups`, next to Spec 074's `laneWakeups`, and are acknowledged with
`milestone_wakeup_acknowledge`. Acknowledgement records handling. It is not a
promotion, a decision or consent. An unavailable route keeps the wakeup
discoverable.

## Surfaces

| Operation | CLI | HTTP | MCP |
| --- | --- | --- | --- |
| Read | `milestone.list PROJECT`, `milestone.get PROJECT ID` | `GET /v1/projects/{project}/milestones[/{id}]` | `milestone_list`, `milestone_get` |
| Create | `milestone.add PROJECT` (JSON on stdin) | `POST /v1/projects/{project}/milestones` | `milestone_add` |
| Edit | `milestone.edit PROJECT ID REVISION` (JSON on stdin) | `PUT .../milestones/{id}` with `revision` | `milestone_edit` |
| Add lane | `milestone.lane.add PROJECT ID REVISION LANE` | `POST .../milestones/{id}/lanes` with `revision` | `milestone_lane_add` |
| Remove lane | `milestone.lane.remove PROJECT ID REVISION LANE --reason TEXT` | `DELETE .../milestones/{id}/lanes/{lane}` with `revision` and `reason` | `milestone_lane_remove` |
| Reopen | `milestone.reopen PROJECT ID REVISION --reason TEXT` | `POST .../milestones/{id}/reopen` with `revision` and `reason` | `milestone_reopen` |
| Activate | `milestone.activate PROJECT ID REVISION` | `POST .../milestones/{id}/activate` with `revision` | `milestone_activate` |
| Cancel | `milestone.cancel PROJECT ID REVISION --reason TEXT` | `POST .../milestones/{id}/cancel` | `milestone_cancel` |
| Wakeups | `milestone.wakeups [PROJECT]` | `GET /v1/projects/{project}/milestones/wakeups` | `attention_list` (`milestoneWakeups`) |
| Acknowledge wakeup | `milestone.wakeup.acknowledge PROJECT ID` | `POST .../milestones/wakeups/{id}/acknowledge` | `milestone_wakeup_acknowledge` |
| Close / resolve check-in | `milestone.close PROJECT ID REVISION [--outcome OUTCOME] --reason TEXT [--relayed QUOTE]` | `POST .../milestones/{id}/close` with `revision`, `outcome`, `reason` | `milestone_close` |

Authority: any verified controller that names the project may use these verbs
([ruling 65](070-small-engine.md#rulings)). Planners record Release Readiness
and Milestone Check-in resolutions via `milestone.close` only after explicit
operator approval in the planner-thread conversation. Explicit `outcome` is
required for `release` (`release_approved`, `held`, `redirected`); `checkpoint`
defaults to `checked` when `outcome` is omitted. No Board/T3 Inbox
`planning_decisions` card is created for milestone check-ins.

Concurrency: every planner write carries the expected `revision`. A mismatch
fails with the current revision and writes nothing. Engine transitions read and
check the revision and attempt state inside their own transaction. After a lost
response, read the milestone before retrying. A repeated write returns its
recorded result. Writes return the new revision and a durable receipt.

Confirmed project removal deletes that project's milestone rows along with its
other planning records, as Spec 074 does for sequences. Archive keeps them
([ruling 75](070-small-engine.md#rulings)).

## Board

- **Planning Roadmap:** member lanes sit under the milestone name, with a count
  such as `3 of 5 lanes done` and the current wait. Lanes outside a milestone
  stay ungrouped.
- **Project view, Plan tab:** one banner above the lane list for the unsettled
  milestone. It shows the title, target, progress and current wait: the lanes
  still open, QA at its pin, the failed-QA evidence, or the check-in. A dropped
  member offers Remove. No new tab.
- **Board Inbox:** no 1-click `planning_decisions` cards are created for milestone
  check-ins or Release Readiness; those conversations happen in the project's
  planner thread.
- Follow the board's label rules: one noun per control, explanations in popovers,
  nothing new in the board header. Check the dark theme in the installed board
  after the roll.

## Delivery cuts

1. **Store, CRUD and membership.** `milestones` and `milestone_lanes`, the
   membership rules, the read and write verbs, project-removal cleanup, a
   migration, and tests for the partial unique index, fenced writes, dropped and
   done members, removal reasons and membership conflicts. No barrier, QA or
   wakeups yet.
2. **Barrier, QA and check-ins.** The barrier transaction, attempts and
   retirement, the pinned QA task, verdict acceptance with its pin check, the
   failure payload, planner-thread Release Readiness and Milestone Check-in
   wakeups (with zero `planning_decisions` Inbox cards), `milestone.close`
   settlement and redirect, next-milestone completion wakeups, MCP attention and
   acknowledgement, and the milestone-qa.md verdict and slices lines. Tests cover
   restart, duplicate events, lost responses, late answers and verdicts after
   retirement, checkpoint restart with no QA admission, and draft assembly that
   starts no barrier.
3. **Board.** The Planning Roadmap group and the Plan tab banner with the
   waiting state and failed-QA evidence.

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
- Assembly happens in `draft`. Adding a done lane, removing a member or redirecting
  never starts a barrier. Only activation, or a member completing in `open`, does.
- A checkpoint attempt restarts with no QA task, pin or admission. Reconciliation
  completes only the intent of an existing attempt.
- One barrier fires once per attempt, in one transaction with its wakeup.
  Restarts and duplicate lane events produce one attempt, one QA task per attempt
  and one wakeup per cause.
- A verdict counts only when accepted at the attempt's pinned SHA while the
  attempt is running. A failed, cancelled or mismatched QA never settles a
  milestone, and it always leaves a durable `milestone_qa_failed` payload.
- Release Readiness and Milestone Check-in wake the project's planner thread
  without creating `planning_decisions` Inbox cards. A release never runs or
  publishes without explicit operator approval recorded via `milestone.close`,
  and approval does not skip Effigy's publish checkpoint.
- The MCP `attention_list` shows unresolved `milestoneWakeups`, and
  acknowledgement is recorded across CLI, HTTP and MCP.
- Every settlement, whatever its outcome, wakes the planner with the results,
  open papercuts and next lanes.

## Interpretations for review

These are choices this spec makes where the settled decisions leave room. Each
can be changed by a ruling.

- Member completion uses the lane `done` status, not sequence end alone. This
  follows Spec 074's durable fact.
- A dropped member blocks until removed. It is never counted as complete or
  silently dropped.
- A verdict counts on acceptance, not on report-ready.
- Release Readiness approval comes before Effigy's publish checkpoint and does
  not replace it.
- A lane belongs to at most one unsettled milestone.
- Activation is the only explicit trigger besides a member completing in `open`.
  Membership edits happen in `draft`, so a partial scope never starts QA or a
  check-in.
- Settled and cancelled milestones are terminal. Their lanes are never regrouped
  into the same milestone.
