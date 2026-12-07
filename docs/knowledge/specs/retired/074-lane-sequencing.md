# Spec 074 — Autonomous lane sequences and checkpoints

Status: superseded by [Spec 076](../076-lane-runways.md) (Tom, 2026-12-07). This
spec describes the live engine until the runway build lands; then it retires.
Audience: planners, Board and engine maintainers

## Problem and authority

A lane currently drains until someone asks its planner what to do next. A
sequence gives the lane an ordered execution plan: stages contain one or more
leads that may be promoted together, and checkpoints wait for operator input
or peer work. The plan is durable Nucleus data, not lane Markdown. The planner assesses
work just before promotion against live `main`.

A plan never authorizes itself. An operator go-ahead authorizes only the next
segment, ending at the next operator checkpoint or the end of the lane. A
segment may include one or more peer-work checkpoints. Existing task admission, dispatch, review and
merge gates remain in force. [Spec 026](../026-planning-records.md) owns planning
records, [Spec 032](../032-operator-decisions.md) owns operator decisions and
[Spec 070](../070-small-engine.md) owns engine transitions and authority. This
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
| `lane_steps` | `id`, `project_id`, `lane_key`, `revision`, `position`, `type` (`stage` or `checkpoint`), `kind` (null for stage; `operator_review`, `ui_check`, `decision`, `replan`, `peer_work` for checkpoint), `title`, `instructions`, `targets` (ordered project and task or lead IDs for `peer_work`), `status` (`pending`, `active`, `halted`, `done`, `reached`), timestamps. Primary key `(id, revision)`; unique `(project_id, lane_key, revision, position)`. |
| `lane_step_leads` | `step_id`, `revision`, `position`, `lead_id`, `task_id` nullable, assessment evidence and timestamps. Primary key `(step_id, revision, lead_id)`; unique `(step_id, revision, position)`; only stages have rows and every stage has at least one. A lead occurs at most once in a lane revision. `task_id` references its single promoted task. |
| `lane_authorizations` | `id`, `project_id`, `lane_key`, `revision`, `start_step_id`, `end_step_id` nullable for lane end, `actor`, `source` and `authorized_at`, `state` (`active`, `superseded`, `revoked`), `ended_at`, `reason`. The end is the first operator checkpoint at or after the start, exclusive, or lane end. At most one authorization is active per lane. |
| `checkpoint_checkins` | `id`, `project_id`, `lane_key`, `revision`, `step_id` nullable for material drift, `cause_key`, `decision_id` (null for check-ins raised after the planner-thread ruling), `handoff_summary`, `options_json`, `response`, `response_actor`, `responded_at`, timestamps. Unique cause per revision; `decision_id` links the existing Inbox decision. An operator checkpoint has at most one check-in per reach. |

`lane_steps` are ordered within a lane, not a replacement for the roadmap's
ordered lanes. A stage's lead order guides assessment; it does not serialize
eligible task dispatch. Validate kinds, references, nonempty titles and stage
membership on write. A peer-work checkpoint requires at least one distinct
target. It can target an existing task in any registered project or a lead in
another project. Resolve public task references at write time and store their
task IDs with the owning project registry ID. Store lead IDs with their project
registry IDs. Project display names can change without changing the target.
A sequence may start or end with a checkpoint and may
contain consecutive checkpoints. An empty sequence has no executable work.
Existing lanes without a sequence retain their current behavior.

Sequence edits use an expected revision. Preserve completed and active steps,
their membership and task links; edits to upcoming work create a new revision.
A full replacement revokes any active authorization. An atomic step edit also
revokes it if the edit touches the authorized segment or its end step. An edit
after that end, or after the old lane end for a lane-end grant, retains the
grant against the original revision and its original steps. A new step is never
covered by an existing grant. Revision history records whether the grant was
kept or ended. This also applies during redirect. Reads return the revision, status, current barrier, authorization and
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
readiness if there is none. If the original lane-end grant ends before an
appended step, the engine ends the grant and wakes the planner to seek a new
go-ahead for that step. A cancelled or failed task, or a task blocked beyond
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
attention for a compatible MCP planner under [Spec 072](../072-mcp-server.md).
An unavailable route keeps attention discoverable. Redelivery after a crash
uses the same identity; an uncertain native send is not blindly repeated.
Each lane has at most one pending planner-thread notice. A new transition
supersedes the previous notice and starts a 60-second settle window. Partial
promotion resets the window for the remaining leads. Before recording a native
send, the engine rereads the lane and retires the notice if its revision,
authorization or actionable condition has changed. A passed checkpoint, cleared
halt or fully promoted stage therefore stops asking for action.

Planner commands record their actor on the transitions they cause. The engine
supersedes both the notice and its open attention when the normal planner route
would send it back to that thread. The sequence still shows any open check-in.
Engine-driven transitions, including stage completion and task failure, remain
eligible for delivery. Existing rules still apply to native send attempts
whose outcome is uncertain.

Planner acknowledgement records handling independently of delivery and does not
grant execution authority. Superseded notices need no acknowledgement. Each
mutation remains fenced by revision and current state, and promotion is idempotent.

At an operator checkpoint, one transaction marks it `reached`, ends the current
authorization, creates or reuses the check-in, and records the planner wakeup.
The check-in is a durable barrier record. It never creates an Inbox decision.
The checkpoint remains reached until the planner passes it with a relayed
operator go-ahead. At lane end the planner assesses completion under the
existing lane close-out rules.

A `peer_work` checkpoint waits within the authorized segment. A lead target
resolves through its promoted task. When every target's task is `done`, the
engine marks the step done and advances to its successor in one transaction.
The existing successor or lane-end wakeup covers the transition. Cancelled or
failed tasks and parked or dropped leads halt the checkpoint with a wakeup
identifying the project, target, state and reason. The planner can resolve the
blocker or revise the halted checkpoint. Task and lead changes across projects
and startup reconcile these transitions using the same durable wakeup keys.

## Assessment and drift

The planner compares each upcoming lead and its dependencies with live `main`
and the live queue before promotion. It may update mundane staleness within the
approved intent: file paths, minor refactors and task-level `dependsOn` needed
for live queue couplings. Record the observed head, changes and rationale with
the assessment. Preserve submitted briefs: revise the lead before promotion, or
use the existing supersession process if a brief was already submitted.

A material change to scope, user-facing behavior or risk pauses promotion and
opens a planner-thread check-in. The planner discusses the evidence and
consequences with the operator in its own thread. Uncertainty about whether
drift is material is treated as material. No lead in that stage is promoted
until the planner passes the check-in with a relayed go-ahead, or revises the
sequence and then passes a fresh one. Already promoted tasks keep their existing lifecycle;
a pause or revocation blocks further promotion, not automatic cancellation.

## Check-in and re-authorization

Operator checkpoints and material drift are discussed in the project's planner thread,
not on the Board or in the T3 Inbox (Tom, 2026-12-05). A reached checkpoint or
a drift halt can wake the planner with the lane, state, next action and
`lane.sequence.get` command in one line. The sequence and MCP attention retain
the step and evidence.
The planner talks with the operator there, adjusts the sequence if needed, and
records the operator's exact words when the go-ahead arrives:

- **Go ahead:** `lane.sequence.authorize PROJECT LANE REVISION --relayed TEXT
  --start-step-id STEP` resolves the open check-in. `STEP` must be the step the
  check-in reports; a go-ahead for any other step is refused, so a retried
  request cannot pass a later checkpoint on an earlier approval. It marks a
  reached checkpoint done and authorizes the next segment through the next
  operator checkpoint or lane end. For material drift, pass the recorded
  `materialDriftWakeupId` as `--drift-wakeup-id`. The grant then acknowledges
  that drift and resumes the unchanged stage. When the last checkpoint passes,
  no segment follows, so the relayed source and reason are kept on an ended
  authorization row (state `superseded`, end reason "Lane sequence drained").
- **Revise first:** `lane.sequence.set` replaces the upcoming steps under the
  revision fence. It may also replace a drift-halted stage that has no linked
  task yet. A reached checkpoint stays fixed, and a revision re-raises its
  check-in at the new revision. Then authorize as above.
- **Wait:** no action. The lane has no active authorization until a go-ahead.

A go-ahead needs the current revision and the operator's relayed words, and the
authorization records that provenance. Passing an operator checkpoint requires
the operator's go-ahead. Stale revisions and repeated go-aheads fail without side effects. An
operator may revoke an active go-ahead at any time.

The authorization, check-in response and any wakeup intent commit together under
the revision fence. Check-ins raised before this ruling may still carry an Inbox
decision. Those decisions stay readable, never prompt the Inbox, and are
withdrawn when the planner's go-ahead resolves their check-in.
`lane.sequence.handoff` is retired. It refuses and points the caller to the
planner thread. MCP planners cannot grant go-ahead (Spec 072).

## Surfaces

These are proposed shapes, subject to the existing service boundary and actor
checks; all writes return revision and durable receipt.

| Operation | CLI | HTTP | MCP |
| --- | --- | --- | --- |
| Read progress | `lane.sequence.get PROJECT LANE` | `GET /v1/planning/{project}/lanes/{lane}/sequence` | `lane_sequence_get` |
| Replace upcoming sequence | `lane.sequence.set PROJECT LANE REVISION` (JSON on stdin) | `PUT .../sequence` with expected revision and steps | `lane_sequence_set` |
| Edit one step | `lane.sequence.step.append [PROJECT] LANE REVISION`, `lane.sequence.step.insert [PROJECT] LANE REVISION BEFORE`, or `lane.sequence.step.remove [PROJECT] LANE REVISION STEP` | `POST .../sequence/steps` | `lane_sequence_step_append`, `lane_sequence_step_insert`, `lane_sequence_step_remove` |
| Operator go-ahead or revoke | `lane.sequence.authorize PROJECT LANE REVISION [--relayed TEXT --start-step-id STEP]` / `lane.sequence.revoke PROJECT LANE REVISION --reason TEXT` | `POST .../sequence/authorizations` / `POST .../sequence/authorizations/{id}/revoke` | no autonomous operator grant; an explicitly instructed planner route records the operator and reason under Spec 070 |
| Assess a lead | `lane.sequence.assess [PROJECT] LANE LEAD` (JSON on stdin) | `POST .../sequence/leads/{id}/assessment` | `lane_sequence_assess` |
| Promote an assessed lead | `item.promote [PROJECT] LEAD` | `POST /v1/planning/{project}/items/{id}/promote` | `item_promote` |
| Assess and promote a stage | `lane.sequence.promote-stage [PROJECT] LANE` (JSON on stdin) | `POST .../sequence/promote-stage` | `lane_sequence_promote_stage` |
| Retired handoff | `lane.sequence.handoff` refuses; discuss in the planner thread | `PUT .../sequence/handoff` refuses | `lane_checkpoint_prepare` refuses |
| Answer legacy check-in | `lane.checkin.answer PROJECT ID OPTION --reason TEXT` (older Inbox decisions only) | `POST /v1/planning/{project}/checkins/{id}/answer` (older decisions only) | None. |

Replacement accepts `revision`, `steps` and a `reason`. Append and insert read one step as JSON on stdin; remove names a pending step or halted peer-work checkpoint. Each uses the same revision fence and validation as replacement. A step
has a stable `id` (generated when omitted), `type`, `title`, `instructions`,
checkpoint `kind`, and stage `leads` with `leadId`. A `peer_work` checkpoint
accepts `targets` entries of the form
`{"type":"task_ref","reference":"project#42"}` or
`{"type":"lead","projectId":"registry-id","leadId":"lead-id"}`. On reads, a
saved task target has `type: "task"`, `projectId` and `taskId`. Each target
includes `progress` with its current state, linked task ID and reference when
available, and a reason when it blocks the checkpoint. Reads return the current
revision, ordered steps, first unfinished barrier and active or most recent
authorization. Each linked lead includes its current task reference, state, and
PR number and URL when recorded; unlinked leads have no task details. The CLI's optional `--relayed` records the operator's exact
instruction when a verified planner grants or revokes authorization; a planner
cannot grant authority by saving a sequence.

Cut 2 records each assessment against the revision, step, authorization,
lead version and observed integration head. A planner uses
`lane.sequence.assess [PROJECT] LANE LEAD` or `lane_sequence_assess` with
`fence: {revision, stepId, authorizationId}`, `itemVersion` from `leadVersions`,
the full `head`, `outcome` and `reason`. For a mundane repair, use `repaired`
and supply the complete `repairedBrief` with any added dependencies. An uncertain case uses
`material_drift`. Record all remaining assessments before using `item.promote`
or MCP `item_promote`. Promotion resolves the lead's lane, active authorization,
assessment and repository. The optional CLI `--sequence` input or MCP `sequence`
object still accepts `{lane, fence, assessmentId}` as an explicit check. Promotion
rechecks the published integration heads for the remaining assessed leads.
A changed item or head requires reassessment.

To assess and promote in one call, send `{fence, head, assessments, repository?}`
to `lane.sequence.promote-stage` or pass it as `stage` to
`lane_sequence_promote_stage` alongside `project` and `lane`. Use the full
published integration SHA of the selected repository. Supply one assessment
per stage lead with `leadId`, `outcome`, `reason`, the current `itemVersion` for
each unlinked lead, and `repairedBrief` for repairs. The engine records the
unlinked assessments together, then uses ordinary atomic promotion for each
eligible lead. An adverse assessment holds the remaining leads before any new
admission. The response gives each lead's outcome and its task reference if
linked. Within the same revision, retries report existing links as
`already_promoted` and can resume interrupted promotion using the same evidence.

A material drift report halts the stage, revokes its authorization and opens
a planner-thread check-in. The go-ahead passes the recorded
`materialDriftWakeupId` as `--drift-wakeup-id`. The acknowledgement stays
effective if the new grant is later revoked. A fresh
grant for a partially promoted stage wakes the planner to reassess its
remaining leads. A recoverable task or lead halt stays at its stage until
the cause clears. A cancelled linked task remains a barrier.

`lane.sequence.get` includes the lane's open `wakeup`. MCP `attention_list`
returns open `laneWakeups` across lanes. Both include the transition,
predecessor, successor, authorization boundary and evidence.
Acknowledge handling with `lane_wakeup_acknowledge` or
`lane.wakeup.acknowledge [PROJECT] ID`. T3 delivery and attention are tracked
independently, so a notice with an uncertain send remains discoverable until
handling is acknowledged or progression makes it obsolete.

Read a reached checkpoint or material-drift check-in in the sequence
(`handoff` on `lane.sequence.get`). It carries the wakeup and revision that fence
the go-ahead. It has no summary or recommendation, because the planner thread
holds that conversation.

Authoring accepts ordered stage lead IDs and checkpoint kind, title and prompt;
it grants no authority. The Board sends the exact revision and start step for the
boundary the operator reviewed. An explicitly instructed verified planner may
record that instruction with its provenance under Spec 070's operator route;
it may not substitute its own judgment. The Project view Plan tab and Planning Roadmap show sequence progress and
each peer target's current state. Lane detail shows ordered steps, task links,
boundary and current wait. The
Board shows check-ins only as lane status, never as Inbox decision cards. All
read the same records and refresh from committed events. These surfaces must distinguish a
paused or halted lane from one merely waiting for tasks.

## Layer 2 and delivery

Layer 1 does not depend on Milestones. Once existing lane close-out records
`lane.status == done`, a future Milestones design (Spec 075) can consume that
durable fact; a completed sequence alone is not that fact.

1. Add versioned sequence storage, authoring and inspection, authorization
   boundaries and concurrency fences. Existing lanes remain unchanged.
2. Add stage assessment and promotion fences, barrier reconciliation, durable
   wakeups and halt recovery for T3 and MCP attention.
3. Add check-ins and re-authorization, then expose
   progress and actions in the Project Plan tab and Planning Roadmap.

Each cut includes migration, restart and concurrency coverage for its boundary.
The Rust line cap was retired in nucleus#1838; it is not a delivery constraint.

## Acceptance

- A saved or revised sequence alone never dispatches work. A go-ahead cannot
  cross its operator checkpoint or survive a revision, revocation or pause.
- All tasks in a stage or peer-work checkpoint must be done before the next step wakes. Cancellation,
  failure, unrecoverable block and unpromotable leads halt with actionable context.
- Restarts, duplicate events, lost responses and competing planners produce one
  linked task per lead and one durable wakeup or check-in per cause. Uncertain
  delivery follows the existing no-blind-retry rule.
- Mundane drift can be repaired with evidence; material or uncertain drift
  reaches the operator before further promotion. Continue, redirect and pause
  have the distinct authorization effects above.
- T3 and MCP planners can discover their work without expanding MCP operator
  authority. Board views agree with durable sequence and decision state.

## Rulings

- Tom, 2026-12-05: checkpoints and material-drift pauses route exclusively
  through the project's planner thread for the operator conversation. They never
  publish one-click Board or T3 Inbox decisions. The planner resumes the lane
  with `lane.sequence.authorize --relayed` after the go-ahead, or revises with
  `lane.sequence.set` first.
- Tom, 2026-12-06, after field feedback from consumer planners:
  - `item.promote` detects that a lead belongs to a sequence; it does not need
    `--sequence`.
  - A planner can promote a whole stage with one command.
  - Sequences take atomic step edits (append, insert, remove) alongside the
    full replace.
  - A checkpoint can wait on another repository's work instead of an operator.
    Scheduled operator check-ins have mostly felt redundant; waiting on peer work
    is the more useful gate.
