# Spec 076 — Lane runways

Status: implemented; approved by Tom on 2026-12-07 ("Yeah this sounds great.
Let's get it going."). Replaces [Spec 074](retired/074-lane-sequencing.md).
Audience: planners, Board and engine maintainers

## Problem

A lane should be able to carry a plan over days and keep moving without the
operator prompting its planner. Spec 074 tried this with a stored execution
graph: stages of leads, per-lead assessment, revision fences and an operator
go-ahead per segment. On 2026-12-06, 4 of 526 lanes used it, and about 92% of
tasks were plain `task.add` with no lane. Every safeguard cost the planner a
command, so a long plan took more work than dispatching tasks one at a time.
Where planners did use it, it served mostly as a list of places to
stop for the operator's visual check.

Ordering alone isn't the missing piece: `dependsOn` and the queue already run
tasks in order. What's missing is something that brings planner judgement
back between waves of work. That judgement looks at what finished, checks it
against the goal and writes the next work against live `main`. It must not
fall back to treating lanes as a bucket for tasks dumped in at dispatch time.

## Model

A lane may hold a **runway**: a short, editable, ordered list of the phases
and gates still ahead. The near horizon is ordinary tasks. The runway holds the
mid and far horizon as intent, not briefs. Briefs are written fresh at the
start of each wave.

A lane with no runway behaves as today. Tasks without a lane stay valid for
reactive work: incidents, papercuts and peer requests.

| Item | Fields |
| --- | --- |
| Phase | `id`, `title`, `intent` (one or two lines), `status` (`pending`, `current`, `done`) |
| Gate | `id`, `kind` (`ui_check` or `decision`), `title`, `status` |

The lane's state is derived:

| State | Meaning |
| --- | --- |
| none | No runway. No wakes. |
| `ready` | A runway has been saved but no lane-tagged work has started. Quiet: a saved plan never dispatches or wakes. |
| `running` | The current item is a phase. The engine drives the wave loop. |
| `waiting_at_gate` | The current item is a gate waiting for the operator. |
| `paused` | The planner or operator paused it. No wakes. |
| `drained` | Every item is done, and the lane is not yet closed. |

A task can carry a lane and a phase. `task.add --lane LANE` links the task to
the lane's current phase automatically. Lane completion stays explicit; see
[Lane completion](#lane-completion). A drained runway never closes the lane by
itself.

### Lane completion

The planner closes a lane explicitly with `lane.status done` and a non-empty
note. A drained runway never closes the lane. Milestone member completion uses
this lane status ([Spec 075](075-milestones.md#member-completion)).

## Rules

1. **Activation.** A `ready` runway becomes active on the first
   `task.add --lane LANE` or on `lane.resume`. If the first item is a
   `ui_check` or `decision` gate, activation lands the lane at that gate, and
   the add is refused with a message naming the gate.
2. **Gates hold.** While a lane waits at a `ui_check` or `decision` gate,
   `task.add --lane LANE` is refused. Lane-less `task.add` is never affected.
   The gate passes with `lane.resume LANE --relayed QUOTE` from the planner
   thread, carrying the operator's exact words, or with the Board's resume
   control. Cross-project order belongs on the downstream task. Set
   `queue.dependsOn: ['other-project#N']` to hold it until the upstream task
   finishes.
3. **Advancing.** The planner moves on with `lane.phase.done LANE`. The next
   item becomes current. Marking a phase done is always explicit.
4. **The wave loop.** Over the lane's tasks, the engine wakes the planner
   when any of these happen:
   - the lane is `running` and has no live lane-tagged task (queued, working,
     reviewing or merging);
   - a lane-tagged task fails, is cancelled, or needs its planner; this wake
     doesn't wait for the rest of the wave;
   - a gate passes and nothing is live, including when the last live task
     finishes after the gate passes;
   - the runway drains with the lane still open.

   Wakes use the existing lane-wakeup delivery: one pending notice per lane, a
   60-second settle, a recheck before sending, and no wake for a change caused
   by that planner thread's own command. There is no acknowledgement command:
   a wake settles when the planner acts on its lane, as rule 6 describes.
   Uncertain-send rules are unchanged.
5. **The digest.** A wake carries a compact digest:
   - the lane, its `doneWhen`, and the current phase with its intent;
   - each task finished since the last wake, with its reference, state, PR and
     a one-line outcome;
   - the `main` head;
   - the next three runway items;
   - any churn flag;
   - one line of commands.

   It cites references, not report bodies. The expected response is to
   dispatch the next wave, advance or revise the runway, pause, or close the
   lane. A drained runway asks the planner to extend it or close the lane,
   never to add tasks.
6. **Unanswered wakes.** A wake that hasn't been acted on after 30 minutes is
   sent once more. Each timer starts when delivery is confirmed. After another
   30 minutes, the lane shows **stalled** on its
   card in the Project plan and Roadmap, and counts in the project's attention
   total. The stalled mark is not an Inbox decision and doesn't appear in the
   Board header. It clears as soon as the planner acts on the lane (any lane
   command or lane-tagged `task.add`) or the lane is paused.
7. **Churn.** A phase that has used 8 tasks or 4 waves without being marked
   done is flagged in the digest and on the lane detail. The flag never
   blocks.
8. **Editing.** `lane.runway.set LANE` replaces the pending items. Done items
   are immutable. The current item can be retitled or re-intented, but can't
   be removed while it has live linked tasks. A current operator gate stays
   in place until the operator passes it. Each set writes one history
   entry: actor, time and a one-line summary of the change. This history is
   how the operator sees a plan drift. An edit retains upcoming item IDs that
   it supplies and assigns new IDs to new items. A settled task keeps its phase
   link if an edit removes that phase. There are no runway revisions or segment
authorizations.
9. **Authority.** Between operator gates, a runway runs on the planner's
   ordinary `task.add` authority. No segment authorization is needed. Only the
   operator passes a `ui_check` or `decision` gate. The 2026-12-05 ruling
   stands: gate conversations happen in the planner thread and never become
   Inbox decision cards.

## Surfaces

| Operation | CLI | MCP |
| --- | --- | --- |
| Read a lane's runway, state, history and open wake | `lane.runway.get [PROJECT] LANE` | `lane_runway_get` |
| Replace the pending runway | `lane.runway.set [PROJECT] LANE` (JSON array on stdin) | `lane_runway_set` |
| Mark the current phase done | `lane.phase.done [PROJECT] LANE` | `lane_phase_done` |
| Pass a gate or unpause | `lane.resume [PROJECT] LANE [--relayed QUOTE]` | none; operator authority stays out of MCP ([Spec 072](072-mcp-server.md)) |
| Pause | `lane.pause [PROJECT] LANE` | `lane_pause` |
| Dispatch into the lane | `task.add --lane LANE` | `task_add` with `lane` |

`lane.put` may include `--horizon`, `--done-when`, `--status-note` and a
`runway` array, so a planner can write the lane, its plan fields (last write
wins per field, without a plan `VERSION`) and its runway in one call. From
the CLI, use `lane.put --runway PATH` with a JSON array file and send the lane
Markdown on stdin. `plan.set` stays for reordering lanes. For either runway
write, supply the current and pending items in order, excluding done items. A
phase takes `type: "phase"`, `title` and `intent`. A gate takes `type: "gate"`,
`title` and `kind`. Writes that specify kind `wait` are refused with
guidance to use `queue.dependsOn`.

`--relayed` is required to pass a current `ui_check` or `decision` gate from
the CLI. The runway history records the exact quote and actor. Resuming a
ready or paused runway brings it to its current item. If that item is an
operator gate, use a separate relay to pass it. A manual add can still link
to the current phase of a paused runway. When the runway has no current phase,
resume or extend it before adding lane-tagged tasks.

The **Board** reuses the existing Project plan, Roadmap and lane detail
screens. A lane card shows its state, current phase, the wave in flight, the
next three items, and gate, stalled or churn badges. Lane detail shows the
full runway, linked tasks per phase and the edit history. The projection reads
only linked task snapshots; unreadable snapshots are omitted, as in the task
listing. The Board keeps projected runway membership and joins task phases from
the current readable task list, falling back to the projection when a task is
absent. A gate has a resume control for the operator. Its request names the
displayed gate ID and is rejected if that gate is no longer current, so a
delayed retry cannot pass another gate.
After an uncertain response, the Board reads the runway directly before offering
another attempt. No new header items.

The **skill** documents these operations in its Planning section: reading
and replacing the runway, advancing a phase, pausing and resuming, passing
an operator gate with `--relayed`, and dispatching work with
`task.add --lane`.

## Migration and retirement

Batch 1 converted the four live Spec 074 sequences in place:
- done steps become done phases;
- pending stages become phases with their titles and instructions as intent.
  Lead links are dropped from the runway and the leads stay in the backlog;
- unfinished checkpoints become gates. `ui_check` keeps its kind.
  `decision`, `operator_review` and `replan` become `decision` gates;
- the active authorization activates the runway at its first unfinished item,
  including when the grant belongs to an older revision;
- a reached checkpoint lands the lane at that gate even after its grant ends.

Tom retired `wait` gates on 2026-12-07. Use task `dependsOn` for cross-project
ordering. On upgrade, completed wait gates remain as done phases. An unfinished
`wait` or legacy `peer_work` checkpoint becomes a `decision` gate at the same
position and status, so the operator can confirm the task dependencies before
advancing the runway.

The following retired, together with their CLI, HTTP and MCP surfaces and tables:
- stages and the lead-to-stage mapping;
- sequence assessment and stage promotion;
- revision fences and segment authorizations;
- check-in records and their answer command;
- the retired handoff.

Leads remain a plain backlog promoted with `item.promote`. A promoted lead
can name its lane.

### Delivery history

Delivery shipped in five batches. Each batch covered its migration, restart
and concurrency boundary, with tests using real stored shapes.

1. **Store.** Added runway items, lane runway state, history, task lane and
   phase links, and the migration that converted the four live sequences.
   Spec 074 tables stayed readable until batch 5 dropped them.
2. **Commands.** Added service, HTTP, CLI and MCP for `lane.runway.get` and
   `set`, `lane.phase.done`, `lane.resume`, `lane.pause` and
   `task.add --lane`, including activation and gate refusal.
3. **Wave loop.** Added the wake triggers, the digest, re-wake and stalled
   marking, and the churn flag, on the existing lane-wakeup delivery.
4. **Board.** Added the lane card, lane detail, history and gate resume on
   the existing screens.
5. **Retirement.** Removed Spec 074's engine paths, surfaces and tables,
   rewrote the skill section, updated Specs 072 and 075, and moved Spec 074
   to `retired/`. Spec 075 keeps using `lane.status done` as the lane
   completion fact ([Lane completion](#lane-completion)); its former
   sequence-state references now point here.

## Acceptance

- Saving a runway never dispatches or wakes. The first lane-tagged add starts
  it.
- A lane at a `ui_check` or `decision` gate refuses lane-tagged adds until the
  operator's go-ahead. Lane-less adds are unaffected.
- Every wave end, failure, passed gate and drained runway reaches the planner
  once, with a digest. An ignored wake becomes visible as stalled, never
  silent.
- Runway edits keep done items and leave a history entry.
- The four live sequences keep their progress and any waiting gate.
- The planner-facing surface is the six operations above.
