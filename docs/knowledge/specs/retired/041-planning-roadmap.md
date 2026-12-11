# 041 — Planning roadmap and lane close-out

Status: implemented
Owner: Nucleus runtime and UI maintainers
Created: 2026-10-03
Decision owner: Tom
Governing refs: [Spec 026](../026-planning-records.md) (lane documents, project
plan, Planning tab), [Spec 019](019-lanes.md) (lanes),
[Spec 040](040-merge-hold-release-prompts.md) (owner prompts and escalation),
[Spec 032](../032-operator-decisions.md) (decisions in the Tasks pipeline)

> **Close-out — historical TypeScript behavior.** The Rust cutover retired the
> time-based lane-drain episodes, including `lane.keep` and escalation, and
> the project next-aim notices described here. Runway drain wakes are current;
> runways and explicit lane completion are owned by
> [Spec 076](../076-lane-runways.md#lane-completion), and milestone QA by
> [Spec 075](../075-milestones.md).
>
> **Idle mark retired (nucleus#2053, 2026-12-09).** The plan `idle` mark and
> the Planning tab's **Idle on purpose** group below are retired: nothing
> produced the mark, so projects group as Active or Dormant only. The rulings
> that describe the mark are kept as history.

## Problem

The Planning tab lists every selected project's lanes in one long column, so
the operator can't read it as a plan. Lanes are never closed, and 108 of 137
are `active` (2026-10-03). Plans stopped changing on 2026-10-01 while work went
on. Nothing tells a planner what to aim at when a project's board drains (Tom,
2026-10-03).

## Rulings (Tom, 2026-10-03)

- The lane is the roadmap step; there is no separate step record.
- A drained lane prompts its planner, then escalates to the operator. Nothing
  closes without a judgment.
- The Tasks tab's pipeline view does not change.
- The Planning tab uses the header's project selector, not one of its own.
- A drained board is not an operator decision (Tom, 2026-10-15). Its next-aim
  notice goes to the plan owner and never escalates; read-only "board is
  drained" cards in the Decisions column were noise the operator could not
  answer.
- An owner can mark a board idle on purpose (Tom, 2026-10-15): `plan.set` takes
  an `idle` reason for a plan with no now or next lane. It answers the
  drained-board prompt, ending an open episode, until work finishes after the
  idle mark or the plan changes (a save without `idle` clears it). The
  Planning tab shows the reason. `idle` stays Nucleus-local and is never exported.
- A project's idle mark ends, and its planner wakes, only when a finished task
  was submitted by that project's planner or by the operator from the board.
  Tom ruled “Own tasks only” on 2026-11-09, then clarified the same day that
  “own” means submitted by the project's planner. A task another planner or
  thread submitted in the same repository does not count; neither do finishes
  in another project's repositories.

## Roadmap

A project's plan is its roadmap: an ordered list of lanes, each a step.

- A plan entry carries `lane`, `note`, `horizon` and `doneWhen`. `horizon` is
  `now`, `next` or `later`; existing entries keep their value. `doneWhen` is one
  line (no CR or LF, at most 300 characters; Tom, 2026-10-04: multi-part criteria
  and lists belong in the lane document) saying what finishes the step; existing entries have none.
- A plan has no step-count cap. The board reads every saved step and saves every
  reorder; the native store is the one validator (known lanes, no repeats,
  `doneWhen`, the expected version, and the request byte bound). A board-side
  limit must not stand in for the store's checks (nucleus#1803).
- **Done** is not a horizon. A plan entry whose lane is `done` or `abandoned`
  shows in a collapsed Done band with its close date and note, and leaves the
  order.
- `plan.set` accepts `next` and `doneWhen`. A `now` or `next` entry without
  `doneWhen` saves, but the tab marks it "done-when not set".
- The plan owner is the project's planner (Spec 058 cutover 5; it was the Spec 042 owner thread, retired 2026-11-02, and before that the agent that last saved the plan). A board save makes the
  operator the owner.

## Lane close-out

- **Drained:** a lane in a plan is drained when it has no unfinished task and
  no open lead, and nothing attached to it has changed for `laneDrainMinutes`
  (Nucleus setting, default 120).
- **Prompt:** Nucleus sends the plan owner one durable notice per drain episode:
  lane, aim, `doneWhen`, the tasks that finished and their outcomes. It asks
  for one of three: close the lane (`lane.status` `done`), brief more tasks
  toward its aim, or keep it with a reason.
- **Keep:** `lane.keep` with a required reason ends the episode. A new episode
  starts after the next drain.
- **Escalation:** after `laneDrainEscalationMinutes` (default 1440) without an
  answer, the lane appears in the Tasks pipeline's Decisions column as a Nucleus-raised item with
  Close and Keep. Keep asks for a reason. An operator-owned plan escalates
  straight away, with no prompt.
- New work attached to the lane (a task or a lead) ends the episode.

## Next aim

A lane can appear in more than one project's saved plan when it lists their
repositories. Each board's drained notice reads its own complete saved order,
horizons and acceptance text. Lane-level drain episodes remain shared and send
one notice per lane, rather than one per project.

When a project's last unfinished task finishes, Nucleus sends the plan owner one
notice per drain episode. A board drains when its work finishes, not by sitting
idle: a project whose latest task finished more than `laneDrainEscalationMinutes`
ago starts no episode (2026-10-03: at go-live every dormant project fired a next
aim at its importer). It carries the top `now` step's aim, `doneWhen`, document
version and open leads, and the first `next` step. It asks for briefs toward
the step, a move from `next` to `now`, or a close. With no `now` or `next` step
it asks for a plan. The text is refreshed from the current plan and lane state
before delivery intent for both lane and project prompts, while the episode
remains open; each episode still has one durable notice. The board episode
never escalates; the Planning tab's Drained flag is the operator's view of it.

Queued or running milestone QA in any of the project's repositories keeps its
board from being drained. Drain evaluation ends an existing project episode
while QA is active, and the delivery-boundary refresh supersedes an unsent
next-aim notice if QA starts before delivery. All active runs count, including
an older run hidden by a newer settled result. Settled or held QA does not
suppress normal drain detection. QA has no lane binding, so lane close-out
notices remain separate. This changes neither the plan nor existing operator
decisions, and grants no authority to launch or repeat QA (Desktop milestone
false-drain report, Tom's Nucleus ownership direction, 2026-10-09).

## Planning tab

Replaces the Plan column in Spec 026's Planning tab.

- **Projects** (nucleus#1531, superseding the 2026-11-07 Planning chooser and
  its expandable rows). Planning has no chooser of its own: the board header's
  project selector scopes it (Tom, 2026-11-21), and nothing new joins the header.
  The list pane groups the projects in scope as Active, Idle on purpose and
  Dormant, one inbox row each with its status in words. Selecting a row shows that
  project's roadmap beside the list; below 1100 points the roadmap opens in place
  of the list with a way back. Spec 026's "Planning tab" owns the row and roadmap
  detail.
- **Find lanes** (nucleus#866) is where a lane is found: the separate Lanes
  destination is folded into this tab. The search reads the same lane records the
  agent CLI uses, scoped by the header selection, with a clearly labelled
  all-projects scope for cross-project discovery. A result shows the lane's title,
  aim and status, and each project that lists it with the lane's horizon there.
  Opening one opens the lane page and keeps the originating plan context: the
  search stays in the list pane, and a lane found outside the selected projects
  stays open until the project filter changes or a complete read confirms it is gone.
  Lane selection and item labels use the project and lane key together; an incomplete
  read does not clear the selection. A shared lane has no single global order, so no step counter is
  shown. Loading, a failed read and a stale plan stay distinct from an empty
  result, and no first page is presented as a total.
- **Now**, **Next** and **Later** are columns of lane cards (nucleus#1531, Tom
  2026-11-22: "lanes as columns"). A card shows the title with a "N need you"
  pill and a Drained flag with its age, the aim clamped to three lines, live tasks
  as a bar by phase with the counts in words and the finished count, and "Done
  when" (a `now` or `next` card without one says it is not set). The counts come
  from the engine task list, never the plan read: until that list is read the card
  says "Loading task counts", and after a failed read with nothing kept "Task
  counts unavailable", so a zero is always a real zero (nucleus#2105). The roadmap's
  Focus is the first Now lane's aim (Tom: "Just go with first lane"). Spec 026's
  "Planning tab" owns the rest of the read view. Side by side (`planningRead.columnsMin`
  and wider) the header and Focus stay in place, each column scrolls its own lanes
  under its heading, and the finished lanes and triage sit in a capped scroll below;
  stacked, the pane scrolls as one (nucleus#1599). Reading shows no controls. **Edit plan** opens a draft, the only place that
  reorders steps or changes a horizon: accessible Up and Down, Move to Now /
  Next / Later, Add to plan for unplanned lanes, a visible draft with Save plan
  and Cancel (Tom, 2026-11-07: no drag-only ordering). Each step's line counts
  finished, live and open-lead work; its task counts come from the same engine
  task-list join the cards read, so an unread list says "Loading task counts" or
  "Task counts unavailable" there instead of zeros (nucleus#2136). A save writes a plan
  version against the version the draft was based on. The board acknowledges the
  version returned by the committed write. A later refresh is a separate read;
  its failure keeps the committed version and never retries the write. An overlapping
  older read cannot replace that version, including across a session refresh; a
  genuinely newer read still publishes.
- **Conflict:** when the saved plan moves past the draft's version, the draft
  stays on screen and cannot be saved. Reapply moves its order and horizons onto
  the saved plan (steps the saved plan no longer has leave the draft); Reload
  discards it. A refused save shows its reason beside the draft.
- **Idle:** a deliberate mark on the draft with a required reason, offered only
  when nothing is in Now or Next. While Now or Next has steps, the draft says how
  to get there and offers Move all to Later. Saving a changed plan or finishing
  new work ends the mark.
- **Failures:** a plan that cannot be read is an error with Retry, never an
  empty plan. Once a project's plan has been read, a failed refresh keeps its last
  readable version, shown as possibly out of date with Retry refreshing. Edit plan,
  Reopen, Mark done and Save wait until a fresh read succeeds; the draft is kept.
  The kept version is per project and per pairing. Other projects stay editable,
  and an expired authorization, an archived or removed project or a new pairing
  drops it. Each project's plan publishes as its own read settles, so a stalled or
  failing project holds only itself, on a cold load as well as a refresh. A late
  read never replaces a newer result. Loading shows its own state.
- **Done:** the "Finished lanes" row, collapsed, with a count, newest first.
- Milestone qualifications live in the task's lane document
  ([milestone QA](../../contracts/milestone-qa.md)).
- Lanes that list the project's repositories but sit outside the plan are named
  under History; Edit plan lists them behind "N unplanned lanes", each with Add to
  plan and Close.
- Selecting a lane card opens the lane page (Spec 026, "Planning tab"): finish
  line, why it's still open, latest status, in flight, waiting to start, recently
  finished, the document and the plans it is in.
- Dark theme only when checked by eye.
- Built in part 1: `plan.get` returns `done` (lanes that sat in the plan and are now `done` or `abandoned`, read from plan history, newest close first) beside `entries`; edits start from the canonical saved order and can retain closed lanes. The Drained flag is in the view model and hidden until part 2. Add to plan puts a lane in Later.
- Built in part 3 (nucleus#866): "Find lanes" reads `shared/lane-finder.ts`; the separate Lanes destination and its table are retired (Spec 019, revision 2026-11-07). The Planning chooser and the lane panel's per-project positions it added were replaced by the header selector (2026-11-21) and the lane page's "Plans it's in" (nucleus#1531).
- Built in part 4 (nucleus#867): the lane panel is the shared `client/lane-screen.tsx`. It shows the aim, the latest document with Read full document (every version, Earlier and Later), and Edit. nucleus#1531 lays it out as the lane page: the document sits in the side column with Open document, and work, leads and papercuts are sections rather than tabs. A save sends the version the text was written against; a newer version blocks the save until the operator uses it as the base or discards their text, and the draft survives leaving the tab. A save's completion clears only the draft it submitted, so a delayed save never clears text typed since, whether for the same lane or another one. Work, Leads and Papercuts sit beside the document at wide sizes and below it at narrow ones. Papercuts are the open leads tagged `papercut`. A count shows only when its read is complete: lane task counts come from the engine task list, and loading or failed reads say so. Lane key, repositories and status sit behind Details.
- Built in part 5 (nucleus#868): selecting a lead from the lane's list opened the shared lead screen (Spec 026, "the lead screen"), retired in nucleus#1941 after it became unreachable. The lane's open lead and papercut lists show eight records and offer the next page from the lane's complete read, so "Showing 8 of N" carries the lane's total and no first page is presented as one.

## Rollout order

The tab ships first, so the operator sees a step before agents are prompted
about it. Prompts and escalation ship second, with the skill update. The
Northstar Chatterbox is warned before the skill changes.

## Implementation notes

- Prompts, escalation and episode bookkeeping run from an hourly bounded store
  pass beside the lane idle-close (`evaluateLaneDrains`), and the notices
  deliver through the durable pending → intent → delivered path hold prompts
  use (`deliverDrainNotices`); nothing is resent blindly and a notice whose
  episode ended before delivery is superseded. Timers are the `laneDrainMinutes`
  (120) and `laneDrainEscalationMinutes` (1440) Nucleus settings.
- Episode state lives on the lane (`lane.drain`) and the project
  (`project.drain`) and is operational: it never bumps the operator-edit
  version, never travels in an export, and re-forms from activity after a
  restart. A keep is recorded on the lane (`lane.keep` — `reason`, `at`,
  `by`) and clears the episode; closing, pausing, new work, an open lead, or
  leaving the plan clears it too. The project episode's `lane` is the top `now`
  step when it began, so a plan that moved on ends the episode.
- The drain moment is detection time, and the escalation timer runs from there,
  so an owner always gets the full window. Episodes start only for saved plans:
  a project nobody ever saved a plan for — including the default
  per-repository project — is never prompted and never escalates, because there
  is no roadmap to aim at and no owner to ask. An owner Nucleus cannot name
  (empty or missing) is treated like an operator-owned plan: its lane escalates
  with no prompt, and its board gets neither. An owner thread that vanished before delivery supersedes
  the notice; the escalation timer still reaches the operator, so an unreachable
  owner is covered rather than lost.
- Escalated lanes reach the operator through the shared decisions data the
  pipeline renders (`lane_drain` cards in the Decisions column, with Close and
  Keep), not a separate surface. Boards have no card. The Planning tab shows the
  Drained flag with its age on the roadmap step.
- A board can drain while its lanes drain, so a fully drained project sends a
  lane close-out prompt and a next-aim notice; they ask different questions and
  dedupe per episode.

Times are first guesses and are settings, not constants (Tom, 2026-10-03).

## Acceptance

| # | Case | Expected |
|---|---|---|
| 1 | Planning tab with one, then three, projects in scope | One row per project grouped Active, Idle on purpose and Dormant, and one roadmap at a time beside the list; no Planning chooser and no header addition |
| 12 | Find lanes from one project, then from the labelled all-projects scope | Results show title, aim, project and status; a lane outside the selected projects opens and keeps the plan context |
| 13 | A lane two projects list | Each project's own horizon is shown; no step counter or global order is implied |
| 14 | Lanes still loading, failed, or a stale plan, then a query with no match | Each says its own state; empty says no match; never a silent empty list |
| 2 | Plan with now, next, later and a done lane | Now, Next and Later columns; Finished lanes collapsed |
| 3 | Move a step from Next to Now and save | New plan version, `horizon: now`; a stale save is refused |
| 4 | `now` step without `doneWhen` | Saves; tab marks it |
| 5 | Lane's last task finishes, no leads, timer passes | One notice to the plan owner |
| 6 | Same drain, before escalation | No second notice |
| 7 | Escalation timer passes | Tasks pipeline item; Close sets `done`; Keep needs a reason |
| 8 | New task or lead on a drained lane | Episode ends; item clears |
| 9 | Project has no unfinished task or queued/running milestone QA | Next-aim notice with the top `now` step and first `next` step |
| 10 | Project with no `now` or `next` step drains | Notice asks for a plan |
| 11 | Pipeline view | Unchanged; existing pipeline tests pass as they are |
| 15 | The plan's latest QA: a queued run, a failed run, a loading read, a failed read, a refresh failure and no run | Each says its own state; the queued run reads as waiting and never as running; Planning offers no QA launch, cancel, teardown retry or removed Runs-tab link |
| 16 | Two healthy projects; one's refresh fails, then recovers; a first read fails; a late older read; an expired authorization; an archived project | The failed project keeps its last readable plan, marked possibly out of date, with its Edit, Reopen and Save off while the other stays editable; a first failure is an error with Retry; a late read changes nothing; expiry and archive drop the kept plan; a fresh read clears the mark |
