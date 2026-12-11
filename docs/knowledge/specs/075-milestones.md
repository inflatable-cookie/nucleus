# Spec 075 — Milestone scope, QA and release approval

Status: active. Approved by Tom on 2026-12-04 and updated on 2026-12-05 and 2026-12-07; simplification ruled on 2026-12-10 (decision 7).
Audience: planners, Board and engine maintainers

## Problem and authority

Lanes run on their own. [Spec 076](076-lane-runways.md) lets each lane move
through its phases and gates without waiting for its siblings, and a
lane closes when its planner records `lane.status done` with a non-empty note
([Spec 076](076-lane-runways.md#lane-completion)). A milestone groups
those parallel lanes under one named scope, checks their combined result, and
brings the operator to a release decision.

A milestone owns its scope, lane memberships, current QA task link and release
outcome. Lanes retain their own execution rules in [Spec 076](076-lane-runways.md).
[Spec 070](070-small-engine.md) governs task admission, and the
[Milestone QA contract](../contracts/milestone-qa.md) governs the QA task
and its report.

## Settled decisions

Rulings by Tom, 2026-12-04:

1. **Scope, not time.** A milestone is a named scope inside one project, such as
   `v0.3.0 Release` or `Round 10 Milestone QA`. Its `targetKind` is
   `milestone_qa` or `release`. It closes when its member lanes
   are complete and its QA settles. Dates never close it.
2. **No mid-milestone synchronisation.** Member lanes run their own phases and
   gates, so a fast lane never waits for a slow sibling. Cross-lane
   technical coupling stays at admission, as planner-added task `dependsOn`
   ([Spec 076](076-lane-runways.md)).
   The milestone schema does not encode it.
3. **Membership is durable and fenced.** Lanes join and leave under an expected
   revision. A lane belongs to at most one unsettled milestone.
4. **Completion starts QA and release readiness.** Once the membership
   and completion rules are met, the milestone enters `qa` and records a
   planner tell; the service reconciler admits the QA task in a later pass
   (decision 7). QA pins `origin/main`. A release needs green QA and explicit
   operator approval.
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
   status. This simplification has landed, and the sections below describe
   only the simplified contract. The one idempotency key it keeps is the
   creation request ID in the Durable model, which stays distinct from the
   removed milestone write receipts.

## Durable model

A milestone records its project, ID, title, scope, target kind, report lane,
status, outcome, revision and optional QA task ID. The QA task owns its
pinned commit, delivery artifact and acceptance history. The report lane is a
lane in the same project.

Membership records keep when and by whom each lane joined or left, with a
reason when membership ends. A lane can be active in only one milestone in its
project. Each write to an existing milestone requires the expected revision
and returns the current revision. The engine advances the revision when it
changes status or links the QA task. Planning history records milestone
changes and operator direction.

Creation requires a caller-chosen request ID. The milestone keeps the
original request ID, input digest and actor so a lost response can be
recovered even after the scope has advanced. An identical retry returns the
current milestone. Reusing the key with different input or a different actor
is refused. For other writes, read the current revision after a lost response.

## Membership and completion

Create a milestone and its initial members in one transaction. A membership
conflict names the milestone that holds the lane. A dropped lane cannot
join. A member that is subsequently dropped remains visible and blocks QA
until it is removed. Removing a member requires a reason. Membership edits
are available while the milestone is open. Settlement and cancellation end
all active memberships.

### Member completion

A member is complete when its lane status is `done` and every runway item
is `done`. A milestone needs at least one active member before QA can start.

Creation, membership edits, a lane status change and runway changes evaluate
completion in the same transaction as the write. When the last member
becomes complete, the planner gets a readiness notice and the milestone
enters `qa`.

## Status

| Status | Meaning |
| --- | --- |
| `open` | Scope can change. QA can start after the next qualifying membership or lane change. After a non-pass verdict, the QA task stays linked. |
| `qa` | The engine is admitting the task or waiting for its accepted report. |
| `ready` | Release QA passed. The planner records the operator's decision with `milestone.close`. |
| `settled` | QA passed for a `milestone_qa` milestone, or the operator approved or held a release. |
| `cancelled` | The planner cancelled an open milestone with a reason. |

If a member reopens during `qa` or `ready`, the milestone goes back to
`open` and clears the QA task link in the same transaction. Previous
tasks remain readable. Any verdict from a task that has lost its link has
no effect.

## QA admission and verdict

Reaching `qa` and admitting the QA task are separate steps. The store
transaction that completes the membership records the `qa` status and the
planner tell; the service reconciler then fetches `origin/main` and admits
one report-only task pinned to its published head. The task delivers the
[Milestone QA record](../contracts/milestone-qa.md) to the milestone's report
lane. Admission and linking commit together, while the milestone is still
`qa` at the revision that requested admission. Reconciliation resumes that
work after a restart.

A verdict takes effect after the planner accepts the exact report artifact
with `nucleus done`. The artifact must match the task's pinned commit. A
pass settles a `milestone_qa` milestone with outcome `passed` or moves a
`release` milestone to `ready`. A fail, incomplete record, pin mismatch or
task cancellation returns it to `open` with the QA task linked. The
planner can inspect the accepted report and reopen a member or change
membership to address the result. Reconciliation alone never starts another
QA task after a non-pass.

## Release approval and settlement

For a `ready` release, the planner consults the operator in the planner thread
and records the decision and a reason via `milestone.close`. The outcome is
`release_approved` or `held` for settlement, or `redirected` to return the
milestone to `open` for follow-up. Redirect clears the QA task link. A new
QA task requires a later scope or completion change.

Approval applies to the commit recorded on the QA task. The release follows
[Spec 070](070-small-engine.md#rulings), including Effigy's publish checkpoint.
Nucleus records the decision. The planner carries out any release on the
operator's instruction.

## Delivery and attention

QA readiness, the verdict and settlement are sent as planner tells. They use
the durable delivery and retry rules in the
[orchestration contract](../contracts/orchestration.md#durable-effects-and-unknown-delivery).
The attention digest (`attention_list`) shows milestones awaiting QA or a
release decision, open milestones with a linked QA result, and pending
milestone notices. The linked task gives the planner the exact report and accepted evidence. Release approval
stays in the planner thread and creates no Board or T3 Inbox decision card.

## Surfaces

| Operation | CLI | HTTP | MCP |
| --- | --- | --- | --- |
| Read | `milestone.list PROJECT`, `milestone.get PROJECT ID` | `GET /v1/projects/{project}/milestones[/{id}]` | `milestone_list`, `milestone_get` |
| Create | `milestone.add [PROJECT]` with JSON, a `requestId` or `--request-id`, and initial lanes | `POST /v1/projects/{project}/milestones` | `milestone_add` |
| Add lane | `milestone.lanes add [PROJECT] ID REVISION LANE` | `POST .../milestones/{id}/lanes` | `milestone_lanes` with `action: add` |
| Remove lane | `milestone.lanes remove [PROJECT] ID REVISION LANE --reason TEXT` | `DELETE .../milestones/{id}/lanes/{lane}` | `milestone_lanes` with `action: remove` |
| Close or redirect | `milestone.close [PROJECT] ID REVISION --outcome OUTCOME --reason TEXT [--relayed QUOTE]` | `POST .../milestones/{id}/close` | `milestone_close` |
| Cancel | `milestone.cancel [PROJECT] ID REVISION --reason TEXT` | `POST .../milestones/{id}/cancel` | `milestone_cancel` |

A verified controller may name the project under the standing rules in
[Spec 070](070-small-engine.md#rulings). Confirmed project removal deletes
its milestone and membership records. Archive keeps them.

The Planning Roadmap and project Plan show milestones, their status, member
lanes and completion, with a link to the current or last QA task. Removed
members are excluded; members ended by settlement or cancellation remain
visible. Lanes outside these groups retain their normal roadmap groups.
