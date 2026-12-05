# Spec 075 — Scope-bound milestones and barrier orchestration

Status: approved design (Tom, 2026-12-04); design reference, not yet built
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

## Durable model

The logical schema follows [Spec 074](074-lane-sequencing.md#durable-model):
opaque text IDs, Unix millisecond times, validated JSON and restricted foreign
keys. A milestone's `revision` is monotonic. Every write bumps it, including
engine transitions.

| Table | Columns and constraints |
| --- | --- |
| `milestones` | `project_id`, `id`, `revision`, `title` (nonempty), `scope`, `target_kind` (`milestone_qa`, `release`, `checkpoint`), `report_lane_key` (required for `milestone_qa` and `release`; a lane of the project that holds the QA record), `status` (`open`, `qa`, `qa_failed`, `check_in`, `settled`, `cancelled`), `outcome` (null until settled: `passed`, `release_approved`, `checked`, `held` or `cancelled`), actor and timestamps. Primary key `(project_id, id)`. |
| `milestone_lanes` | `project_id`, `milestone_id`, `lane_key`, `state` (`active` or `ended`), `added_revision`, `added_by`, `added_at`, `ended_at`, `ended_reason` (`removed`, `settled` or `cancelled`), `ended_by` and `reason`. Foreign keys to `milestones` and to the project's lane. A partial unique index on `(project_id, lane_key)` where `state = 'active'`. |
| `milestone_barriers` | `project_id`, `milestone_id`, `attempt` (1, 2, … per milestone), `pin_sha` (set once, fixed for the attempt), `qa_task_id` (unique when set), `verdict` (`pass`, `fail` or `incomplete`; null until accepted), `verdict_artifact` (lane key, version and digest), `decision_id` (unique when set; the Inbox decision for a check-in), `cause` for a non-pass verdict, and timestamps. Primary key `(project_id, milestone_id, attempt)`. At most one unsettled attempt per milestone. |
| `milestone_wakeups` | `id` (primary key), `project_id`, `milestone_id`, `attempt`, `transition`, `cause_key` unique with `(project_id, milestone_id, attempt, transition)`, `payload` (validated JSON), `created_at`, `settled_at` and `acknowledged_by`. |

Wakeup transitions are `milestone_barrier_ready`, `milestone_qa_reported`,
`milestone_qa_failed`, `milestone_checkin_raised`, `milestone_redirected` and
`milestone_settled`.

Reuse, not duplication:

- Lane completion is the `planning_lanes` status, which Spec 041 and Spec 074
  own. Sequence state is Spec 074's.
- A check-in's answer is the `planning_decisions` record. The barrier stores the
  decision ID only and never a second answer.
- The QA task, its lane document and its admission are Spec 070's and
  [milestone-qa.md](../contracts/milestone-qa.md)'s.
- Every milestone write appends to the project's planning history with actor,
  time and reason.

## Membership rules

1. A lane has at most one active membership per project. Settling or cancelling
   a milestone ends its memberships, so the lane can join the next one.
2. A lane may join only while its status is `open` or `done`. A `dropped` lane is
   refused.
3. Membership writes need `status = open`. From `qa`, `qa_failed`, `check_in` or
   a settled or cancelled state, the planner reopens first.
4. Removing a lane requires a reason. Removing a `dropped` member is how the
   planner clears the barrier.
5. A `dropped` member stays visible as abandoned and blocks the barrier until it
   is removed. It never counts as complete.
6. A barrier needs at least one active member.
7. Reopening a member lane after the barrier fired changes nothing about a pinned
   attempt. The attempt settles on its own verdict. A later barrier starts a new
   attempt.

### Member completion

A member is complete when its lane status is `done`. For a sequenced lane, the
sequence must also have no `pending`, `active` or `halted` step and no checkpoint
waiting for an answer. Spec 074 says a completed sequence alone is not the
durable fact, so `done` remains the authority and the sequence check only guards
against closing a lane with work still in it.

## Status and barrier

| From | Event | To |
| --- | --- | --- |
| `open` | All members complete; `milestone_qa` or `release` | `qa`, with a new attempt |
| `open` | All members complete; `checkpoint` | `check_in`, with a new attempt and decision |
| `qa` | Accepted `pass`; `milestone_qa` | `settled` (`passed`) |
| `qa` | Accepted `pass`; `release` | `check_in` (Release Readiness) |
| `qa` | Accepted `fail` or `incomplete`, or QA cancelled before acceptance | `qa_failed` |
| `qa_failed` | Reopen | `open` |
| `check_in` | Approve release, or Continue on a checkpoint | `settled` (`release_approved` or `checked`) |
| `check_in` | Hold | `settled` (`held`) |
| `check_in` | Redirect | `open` |
| `open` or `qa_failed` | Cancel | `cancelled` |

A barrier transaction runs in one SQLite transaction. It checks that the
milestone is `open` and its members are complete at the revision it read. It
inserts the next attempt, moves the status, writes the `milestone_barrier_ready`
wakeup and bumps the revision. For a checkpoint it also inserts the Inbox decision
and links it. Commit those together.

Outward effects run after the commit, with intent recorded first:

- **QA admission.** Fetch `origin/main` and record it as the attempt's `pin_sha`.
  Admit a report-only task pinned there (`task.add --planning-commit`, per
  [milestone-qa.md](../contracts/milestone-qa.md)), with `queue.reportOnly` and
  `queue.reportLane` set to the milestone's report lane. The admission key is
  `milestone:<id>:<attempt>`. Store the returned `qa_task_id`. An uncertain
  admission is read back by that key before any retry, following the
  [no-blind-retry rule](../contracts/orchestration.md#durable-effects-and-unknown-delivery).
- **Reconciliation.** On start and after lane, milestone or decision events,
  derive missing work from durable state: an attempt with no `pin_sha` or
  `qa_task_id` gets its admission, and an open attempt with no wakeup gets one.
  Cause keys make all of this idempotent.

### Verdict

- A QA task reaching `report_ready` writes `milestone_qa_reported`. It does not
  change status.
- The verdict counts only when the record is accepted (`nucleus complete`,
  per milestone-qa.md). Acceptance commits the verdict, the artifact, the status
  change and the wakeup together.
- The verdict is honoured only when the artifact's SHA equals the attempt's
  `pin_sha`. A mismatch becomes `incomplete` with cause `pin_mismatch`.
- A QA task that reaches `cancelled` before acceptance becomes `incomplete` with
  cause `qa_cancelled`. The milestone goes to `qa_failed` with a
  `milestone_qa_failed` wakeup. No failed or cancelled run ever settles a
  milestone.
- milestone-qa.md gains a machine-readable `verdict` line (`pass`, `fail` or
  `incomplete`). Cut 2 owns that change, in the same PR as the reader.

### Check-ins and redirect

Decisions follow Spec 032, with the options and consequences Spec 032 requires.

- **Release Readiness** (`release`): the question names the pinned SHA. Choices
  are `Approve release` (recommended when QA passed), `Redirect` and `Hold`.
  Approval lets the planner run the release pipeline at that SHA, on the
  operator's instruction ([Spec 070 ruling 78](070-small-engine.md#rulings)). It
  does not replace Effigy's publish checkpoint, which stays the single approval
  to tag and publish ([ruling 73](070-small-engine.md#rulings)). Nucleus never
  runs or publishes a release itself.
- **Milestone Check-in** (`checkpoint`): choices are `Continue` (recommended),
  `Redirect` and `Hold`. The handoff summarises members, open papercuts and the
  next lanes.

`Redirect` from any check-in reopens the milestone and wakes the planner with
the operator's direction. Redirect itself authorises nothing. A held or settled
check-in wakes no one.

### Settle

On settle, the transaction ends the memberships, sets the outcome and writes
`milestone_settled`. That wakeup gives the planner the results: member lanes and
their final status, the QA pin and verdict, open papercuts, and the lanes in the
plan's `next` horizon. The planner proposes the next milestone. Nothing creates
one automatically.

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
| Reopen | `milestone.reopen PROJECT ID REVISION --reason TEXT` | `POST .../milestones/{id}/reopen` | `milestone_reopen` |
| Cancel | `milestone.cancel PROJECT ID REVISION --reason TEXT` | `POST .../milestones/{id}/cancel` | `milestone_cancel` |
| Acknowledge wakeup | `milestone.wakeup.acknowledge PROJECT ID` | `POST .../milestones/wakeups/{id}/acknowledge` | `milestone_wakeup_acknowledge` |
| Answer check-in | `decision.answer` (Spec 032) | the existing decision endpoint | No operator-only answer. A planner may record a relayed chat answer that names an option, under [ruling 67](070-small-engine.md#rulings). |

Authority: any verified controller that names the project may use these verbs
([ruling 65](070-small-engine.md#rulings)). None is operator-only. The
Release Readiness and Milestone Check-in answers stay operator answers on the
Board Inbox or the CLI. An MCP token can't answer them
([Spec 072](072-mcp-server.md#actor-identity-and-authority)).

Concurrency: every planner write carries the expected `revision`. A mismatch
fails with the current revision and writes nothing. Engine transitions read and
check the revision inside their own transaction. After a lost response, read the
milestone before retrying. A repeated write returns its recorded result. Writes
return the new revision and a durable receipt.

Project removal: a confirmed removal deletes the milestone tables with the
project's other planning records, as Spec 074 does for sequences. Archive keeps
them ([ruling 75](070-small-engine.md#rulings)).

## Board

- **Planning Roadmap:** member lanes sit under the milestone name, with a count
  such as `3 of 5 lanes done` and the current wait. Lanes outside a milestone
  stay ungrouped.
- **Project view, Plan tab:** one banner above the lane list for the unsettled
  milestone. It shows the title, target, progress and current wait: the lanes
  still open, QA at its pin, or the check-in. A dropped member offers Remove.
  No new tab.
- **Board Inbox:** a check-in is a decision card titled with the milestone name,
  showing its handoff and choices. The card and the planner's thread card read
  the same record ([ruling 67](070-small-engine.md#rulings)).
- Follow the board's label rules: one noun per control, explanations in popovers,
  nothing new in the board header. Check the dark theme in the installed board
  after the roll.

## Delivery cuts

1. **Store, CRUD and membership.** `milestones` and `milestone_lanes`, the
   membership rules, the read and write verbs, project-removal cleanup, a
   migration, and tests for the partial unique index, fenced writes, dropped and
   done members, and removal reasons. No barrier, QA or wakeups yet.
2. **Barrier, QA and check-ins.** The barrier transaction, attempts, the pinned
   QA task, verdict acceptance with its pin check, the Release Readiness and
   Milestone Check-in decisions, settle, redirect, wakeups, MCP attention and
   acknowledgement, and the milestone-qa.md verdict line. Tests cover restart,
   duplicate events and lost responses.
3. **Board.** The Planning Roadmap group, the Plan tab banner, and the Inbox card
   copy.

## Acceptance

- A milestone never closes on a date. It settles only through the barrier.
- A lane joins one unsettled milestone. A stale revision fails and reports the
  current one.
- A member counts as complete only when its lane is `done`. A dropped member
  blocks the barrier until removed.
- One barrier fires once per attempt, in one transaction with its wakeup.
  Restarts and duplicate lane events produce one attempt, one QA task per attempt
  and one wakeup per cause.
- A verdict counts only when accepted at the attempt's pinned SHA. A failed or
  cancelled QA never settles a milestone.
- A release never runs or publishes without a Release Readiness approval, and
  the approval does not skip Effigy's publish checkpoint.
- MCP tokens can't answer operator-only check-ins. The attention list shows the
  wakeup, and acknowledgement is recorded.
- A settled milestone wakes its planner with the results, open papercuts and
  next lanes.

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
