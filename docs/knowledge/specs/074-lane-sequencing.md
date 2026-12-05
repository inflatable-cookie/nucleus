# Spec 074 — Autonomous lane sequences and checkpoints

Status: approved; design reference
Audience: planners, Board and engine maintainers

## Problem and authority

A lane currently drains until someone asks its planner what to do next. A
sequence gives the lane an ordered execution plan: stages contain one or more
leads that may be promoted together; checkpoints stop execution for operator
input. The plan is durable Nucleus data, not lane Markdown. The planner assesses
work just before promotion against live `main`.

A plan never authorizes itself. An operator go-ahead authorizes only the next
segment, ending at the next checkpoint or the end of the lane. A checkpoint is
not permission to cross itself. Existing task admission, dispatch, review and
merge gates remain in force. [Spec 026](026-planning-records.md) owns planning
records, [Spec 032](032-operator-decisions.md) owns operator decisions and
[Spec 070](070-small-engine.md) owns engine transitions and authority. This
spec adds sequence mechanics to those contracts, not a new task lifecycle.
The engine makes deterministic transitions from stored evidence and records
side-effect intent before delivery; planner judgment assesses work and prepares
handoffs. A planner cannot infer operator consent from silence or a saved plan.

## Durable model

The following is the logical SQLite schema; IDs are opaque text, times are Unix
milliseconds, JSON columns contain validated JSON, and foreign keys are
restricted rather than cascading away history. A sequence revision is a
monotonic integer per project and lane. The existing project and lane identities,
item, task and decision records remain authoritative. Steps have stable IDs;
order is unique within a revision and lane. Revision snapshots preserve prior
steps, their lead mappings and authorization evidence. Confirmed project removal
explicitly disposes of its sequence history with the other planning records;
ordinary edits do not delete it. Implementations may use normalized history
tables as long as they preserve these constraints.

| Table | Columns and constraints |
| --- | --- |
| `lane_steps` | `id`, `project_id`, `lane_key`, `revision`, `position`, `type` (`stage` or `checkpoint`), `kind` (null for stage; `operator_review`, `ui_check`, `decision`, `replan` for checkpoint), `title`, `instructions`, `status` (`pending`, `active`, `halted`, `done`, `reached`), timestamps. Primary key `(id, revision)`; unique `(project_id, lane_key, revision, position)`. |
| `lane_step_leads` | `step_id`, `revision`, `position`, `lead_id`, `task_id` nullable, assessment evidence and timestamps. Primary key `(step_id, revision, lead_id)`; unique `(step_id, revision, position)`; only stages have rows and every stage has at least one. A lead occurs at most once in a lane revision. `task_id` references its single promoted task. |
| `lane_authorizations` | `id`, `project_id`, `lane_key`, `revision`, `start_step_id`, `end_step_id` nullable for lane end, `actor`, `source` and `authorized_at`, `state` (`active`, `superseded`, `revoked`), `ended_at`, `reason`. The end is the first checkpoint at or after the start, exclusive, or lane end. At most one authorization is active per lane. |
| `checkpoint_checkins` | `id`, `project_id`, `lane_key`, `revision`, `step_id` nullable for material drift, `cause_key`, `decision_id`, `handoff_summary`, `options_json`, `response`, `response_actor`, `responded_at`, timestamps. Unique cause per revision; `decision_id` links the existing Inbox decision. A checkpoint has at most one check-in per reach. |

`lane_steps` are ordered within a lane, not a replacement for the roadmap's
ordered lanes. A stage's lead order guides assessment; it does not serialize
eligible task dispatch. Validate kinds, references, nonempty titles and stage
membership on write. A sequence may start or end with a checkpoint and may
contain consecutive checkpoints. An empty sequence has no executable work.
Existing lanes without a sequence retain their current behavior.

Sequence edits use an expected revision. Preserve completed and active steps,
their membership and task links; edits to upcoming work create a new revision.
A revision change revokes any active authorization before it can be used;
obtain a fresh go-ahead for the revised segment. This includes edits made during
redirect. Reads return the revision, status, current barrier, authorization and
linked task IDs. Conflicting writes fail with the current revision; a lost
response is resolved by reading it before retrying. Audit actor, time and reason
for authorization, revocation and revision changes.

## Barrier, wakeup and reconciliation

The first authorized step is made ready for planner assessment. Only one step
is active per lane. For a stage, the planner assesses every lead and records its
assessment against the revision and observed `main` head. It promotes eligible
leads through the existing atomic item promotion path. A stage becomes active
when promotion starts and cannot complete until every mapped lead has a linked
task and every linked task is `done`. A parked, dropped, missing or otherwise
unpromotable lead halts the stage for planner disposition; it is never silently
counted as done. The existing promotion idempotency and a unique lead/task link
prevent duplicate admission on retry. Planner actions must recheck the current
revision, authorization, step and lead state at promotion; stale assessments or
commands fail closed. Reassess if `main` has moved since the assessment.

When the last linked task reaches `done`, one transaction marks the stage done
and records a `lane_step_ready` wakeup for its successor, or records lane-end
readiness if there is none. A cancelled or failed task, or a task blocked beyond
automated recovery, instead halts the active stage and records a wakeup with
lane, revision, step, affected task IDs, states and concrete wait or failure
evidence. The planner resolves the cause under existing task and planning rules;
no automatic skip or advance occurs. A later recovery re-evaluates the barrier.

A wakeup carries a stable ID and cause key `(lane, revision, step, transition)`
plus the predecessor and successor, authorization boundary and relevant task
outcomes. Commit the transition and unique wakeup intent together. Reconciliation
on task changes and restart derives missing intents from durable state, and
reuses the same key. Delivery follows Spec 070's planner routing and uncertain
send rules: deliver to the responsible T3 planner when routable; expose pending
attention for a compatible MCP planner under [Spec 072](072-mcp-server.md).
An unavailable route keeps attention discoverable. Redelivery after a crash
uses the same identity; an uncertain native send is not blindly repeated.
When the final lead of a stage is promoted, its open `ready` wakeups are
retired in the same transaction. Before delivery, the engine also retires a
`ready` wakeup if its stage no longer needs promotion under that authorization.
Partial stages and checkpoint handoffs still receive attention.
Planner acknowledgement records handling, not promotion or consent. Duplicate
notifications and interrupted handling are safe because each mutation is fenced
by revision and current state and promotion is idempotent.

At a checkpoint, one transaction marks it `reached`, ends the current
authorization, creates or reuses the linked Inbox decision and check-in, and
records the planner wakeup. The check-in shows that its handoff is being
prepared until the planner publishes it with a recommendation. The checkpoint
remains reached until the operator records a response. At lane end the planner
assesses completion under the existing lane close-out rules.

## Assessment and drift

The planner compares each upcoming lead and its dependencies with live `main`
and the live queue before promotion. It may update mundane staleness within the
approved intent: file paths, minor refactors and task-level `dependsOn` needed
for live queue couplings. Record the observed head, changes and rationale with
the assessment. Preserve submitted briefs: revise the lead before promotion, or
use the existing supersession process if a brief was already submitted.

A material change to scope, user-facing behavior or risk pauses promotion and
raises an Inbox check-in with the evidence, consequences and a recommendation.
Uncertainty about whether drift is material is treated as material. No lead in
that stage is promoted until the operator responds and the resulting sequence
has a valid authorization. Already promoted tasks keep their existing lifecycle;
a pause or revocation blocks further promotion, not automatic cancellation.

## Check-in and re-authorization

The checkpoint handoff identifies the lane and checkpoint, completed tasks and
outcomes, relevant evidence, upcoming work, risks and a recommendation. It
presents these exact actions:

- **Continue:** record the operator response and atomically authorize the
  unchanged next segment through the next checkpoint or lane end, and mark the
  checkpoint done. Wake the planner for its first step; assessment is still required.
- **Redirect:** record the response, revoke any active authorization and wake
  the planner with the operator's direction. The planner revises upcoming work
  and requests a fresh go-ahead; redirect itself authorizes no promotion.
- **Pause:** record the response and leave the lane without active authorization.
  Resume requires a fresh go-ahead. A later wakeup leaves the lane paused.

Every answer closes the reached checkpoint. Redirect requires a revised
sequence and a fresh go-ahead. If the operator pauses a material-drift check-in,
the later go-ahead names the drift wakeup they reviewed. Continue authorizes
the unchanged segment for material drift and the next segment for a checkpoint.
An operator may revoke an active go-ahead at any time.

The response, decision closure, authorization change and any wakeup intent
commit together under the check-in and revision fence. Duplicate answers return
the recorded outcome. Conflicting or stale answers fail without side effects.
A revision change withdraws older unanswered decisions. The Board and
planner-thread cards represent the same decision. The native Inbox offers
Continue and Pause. Record Redirect with its direction in Board Inbox or
through a verified planner. An explicitly relayed operator answer follows
Spec 070's decision rules. MCP planners can query attention and publish a
handoff, but their token alone cannot answer an operator-only check-in or
grant go-ahead (Spec 072). The decision remains in the Inbox if a planner or
notification route is unavailable.

## Surfaces

These are proposed shapes, subject to the existing service boundary and actor
checks; all writes return revision and durable receipt.

| Operation | CLI | HTTP | MCP |
| --- | --- | --- | --- |
| Read progress | `lane.sequence.get PROJECT LANE` | `GET /v1/planning/{project}/lanes/{lane}/sequence` | `lane_sequence_get` |
| Replace upcoming sequence | `lane.sequence.set PROJECT LANE REVISION` (JSON on stdin) | `PUT .../sequence` with expected revision and steps | `lane_sequence_set` |
| Operator go-ahead or revoke | `lane.sequence.authorize PROJECT LANE REVISION` / `lane.sequence.revoke PROJECT LANE REVISION --reason TEXT` | `POST .../sequence/authorizations` / `POST .../sequence/authorizations/{id}/revoke` | no autonomous operator grant; an explicitly instructed planner route records the operator and reason under Spec 070 |
| Publish handoff | `lane.sequence.handoff PROJECT LANE` (JSON on stdin) | `PUT .../sequence/handoff` | `lane_checkpoint_prepare` |
| Answer check-in | `lane.checkin.answer PROJECT ID OPTION --reason TEXT` | `POST /v1/planning/{project}/checkins/{id}/answer` | Read through attention. No operator-only answer. |

Cut 1 accepts `revision`, `steps` and a `reason` for sequence writes. A step
has a stable `id` (generated when omitted), `type`, `title`, `instructions`,
checkpoint `kind`, and stage `leads` with `leadId`. Reads return the current
revision, ordered steps, first unfinished barrier and active or most recent
authorization. The CLI's optional `--relayed` records the operator's exact
instruction when a verified planner grants or revokes authorization; a planner
cannot grant authority by saving a sequence.

Cut 2 records each assessment against the revision, step, authorization,
lead version and observed integration head. A planner uses
`lane.sequence.assess [PROJECT] LANE LEAD` or `lane_sequence_assess` with
`fence: {revision, stepId, authorizationId}`, `itemVersion` from `leadVersions`,
the full `head`, `outcome` and `reason`. For a mundane repair, use `repaired`
and supply the complete `repairedBrief` with any added dependencies. An uncertain case uses
`material_drift`. Record all remaining assessments before using
`item.promote --sequence` (JSON on stdin) or MCP `item_promote` with
`sequence: {lane, fence, assessmentId}`. Promotion rechecks the published
integration heads for the remaining assessed leads. A changed item or head
requires reassessment.

A material drift report halts the stage, revokes its authorization and opens
an Inbox check-in. To grant fresh authorization after a Pause on that check-in,
pass the recorded `materialDriftWakeupId` as `--drift-wakeup-id`. The
acknowledgement stays effective if the new grant is later revoked. A fresh
grant for a partially promoted stage wakes the planner to reassess its
remaining leads. A recoverable task or lead halt stays at its stage until
the cause clears. A cancelled linked task remains a barrier.

MCP `attention_list` returns unresolved `laneWakeups`, including their
transition, predecessor, successor, authorization boundary and evidence.
Acknowledge handling with `lane_wakeup_acknowledge` or
`lane.wakeup.acknowledge [PROJECT] ID`. T3 delivery and attention are tracked
independently, so a notice with an uncertain send remains discoverable until
handling is acknowledged or progression makes it obsolete.

Read a reached checkpoint or material-drift handoff in the sequence. To
publish it, supply its `revision`, `wakeupId`, `summary` and
`recommendation`. A summary without a recommendation saves a draft. To update
or publish that draft, pass its `previousSummary`. A published handoff is
fixed so the operator answers the evidence they saw. Use the handoff's `id`
when answering through the check-in command.

Authoring accepts ordered stage lead IDs and checkpoint kind, title and prompt;
it grants no authority. The Board sends the exact revision and start step for the
boundary the operator reviewed. An explicitly instructed verified planner may
record that instruction with its provenance under Spec 070's operator route;
it may not substitute its own judgment. The Project view Plan tab shows each
lane's ordered steps, progress, task links, boundary and current wait. The
Planning Roadmap shows sequence progress and checkpoint state on the lane; the
Board Inbox shows actionable check-ins and their handoffs. All read the same
records and refresh from committed events. These surfaces must distinguish a
paused or halted lane from one merely waiting for tasks.

## Layer 2 and delivery

Layer 1 does not depend on Milestones. Once existing lane close-out records
`lane.status == done`, a future Milestones design (Spec 075) can consume that
durable fact; a completed sequence alone is not that fact.

1. Add versioned sequence storage, authoring and inspection, authorization
   boundaries and concurrency fences. Existing lanes remain unchanged.
2. Add stage assessment and promotion fences, barrier reconciliation, durable
   wakeups and halt recovery for T3 and MCP attention.
3. Add checkpoint handoffs, Inbox decisions and re-authorization, then expose
   progress and actions in the Project Plan tab and Planning Roadmap.

Each cut includes migration, restart and concurrency coverage for its boundary.
The Rust line cap was retired in nucleus#1838; it is not a delivery constraint.

## Acceptance

- A saved or revised sequence alone never dispatches work. A go-ahead cannot
  cross its checkpoint or survive a revision, revocation or pause.
- All tasks in a stage must be done before the next step wakes. Cancellation,
  failure, unrecoverable block and unpromotable leads halt with actionable context.
- Restarts, duplicate events, lost responses and competing planners produce one
  linked task per lead and one durable wakeup or check-in per cause. Uncertain
  delivery follows the existing no-blind-retry rule.
- Mundane drift can be repaired with evidence; material or uncertain drift
  reaches the operator before further promotion. Continue, redirect and pause
  have the distinct authorization effects above.
- T3 and MCP planners can discover their work without expanding MCP operator
  authority. Board views agree with durable sequence and decision state.
