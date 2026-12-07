---
name: nucleus
description: Use Nucleus to manage a project plan, lanes, leads, papercuts and operator decisions, dispatch approved work or review an existing PR, inspect or steer tasks, and follow an assigned worker or reviewer protocol.
---

## Planning and tasks

Use the installed `nucleus` from a verified T3 thread. Planning commands
default to that thread's project when it has one. Name the target for work in
another project or from a scratch thread. On first contact, retry if the
engine is still verifying the thread.
Use `nucleus <command> --help` for exact arguments. `nucleus ui` prints a
one-use board link for the current authority. A plan or decision records
intent. Dispatch, scope changes and outward actions require their own authority.

- Read lanes and the current plan with `nucleus plan.get [PROJECT]`. Update the
  order with `plan.set [PROJECT] VERSION` and a JSON array on stdin. Each entry
  has `key`, `horizon` (`now`, `next` or `later`), `doneWhen` and `statusNote`.
  Use the current version and keep unrelated entries. `lane.put` reads Markdown
  on stdin. `lane.status` records the disposition.
- A lane sequence orders **Stages** (groups of leads eligible for joint
  promotion) and **Checkpoints** (`operator_review`, `ui_check`, `decision`,
  `replan`, `peer_work`). A Stage is a coherent group of tasks that can run autonomously
  together, not a single task. Avoid one-task Stages and Checkpoints between
  individual tasks; let consecutive Stages chain under one authorization.
  Use operator checkpoints for real operator gates, including visual sign-off
  (`ui_check`). A go-ahead covers the segment up to the next operator
  checkpoint, exclusive, or lane end. It covers any `peer_work` checkpoints
  in that segment. The engine advances a stage after every mapped lead has a linked task and
  every linked task is `done`; a failed, cancelled or unrecoverably blocked
  task, or an unpromotable lead, halts it.
- Read a sequence with `lane.sequence.get [PROJECT] LANE`, including each linked
  task's current reference, state and recorded PR, and each peer target's state.
  Replace upcoming
  steps with `lane.sequence.set [PROJECT] LANE REVISION [--reason TEXT]` and a
  JSON array on stdin. For one step, use `lane.sequence.step.append [PROJECT]
  LANE REVISION` or `lane.sequence.step.insert [PROJECT] LANE REVISION BEFORE`
  with a step as JSON on stdin, or `lane.sequence.step.remove [PROJECT] LANE
  REVISION STEP`. MCP exposes `lane_sequence_step_append`,
  `lane_sequence_step_insert` and `lane_sequence_step_remove`.
  Replacement or an edit touching the authorized segment ends the go-ahead.
  An edit after its end keeps the original grant, which never covers new steps.
  Assess the leads against live `main` and the queue. Run
  `lane.sequence.promote-stage [PROJECT] LANE` with JSON on stdin containing
  `fence: {revision, stepId, authorizationId}`, the full `head`, and an
  `assessments` entry for each `leadId` with its `outcome` and `reason`.
  Use `itemVersion` from `leadVersions` for every unlinked lead. Set
  `repository` in the payload to select the repository for that head.
  Use `ready` when unchanged, `repaired` with a complete
  `repairedBrief` for mundane staleness such as paths, small refactors or queue
  dependencies, and `material_drift` for scope, behavior, risk or uncertainty;
  material drift stops further promotion for operator input. Use
  `unpromotable` when a lead cannot be promoted. If every remaining lead is
  eligible, the command promotes them and reports their task references.
  Assessments apply to unlinked leads. The command reports an existing task
  reference for each linked lead, including on retry. MCP uses
  `lane_sequence_promote_stage` with the payload in `stage`. For individual
  promotion, record any missing assessments with
  `lane.sequence.assess [PROJECT] LANE LEAD` using the same fence and head plus
  the lead's item version and assessment. Then run
  `item.promote [PROJECT] ID`, which uses the saved sequence and assessment.
  MCP uses `lane_sequence_assess` and `item_promote`.
- Sequencing patterns:
  - `item.promote [PROJECT] ID` links a sequenced lead's task to its stage.
    A direct `task.add` admits a standalone task and leaves the stage waiting
    for its lead. Read the stage's linked tasks with `lane.sequence.get`.
  - Stages take leads. Turn a papercut into a lead before sequencing it.
  - `lane.sequence.set` replaces every upcoming step and ends the current
    go-ahead. Atomic edits outside the authorized segment retain it.
  - Not every run needs a sequence. When the next brief depends on what the
    current task finds, dispatch it alone and write the next brief when its
    completion notice arrives.
  - For lane order across repositories, use a `peer_work` checkpoint. Its
    `targets` can include `{"type":"task_ref","reference":"project#42"}` and
    `{"type":"lead","projectId":"registry-id","leadId":"lead-id"}` for a lead
    in another project. The checkpoint passes when all target tasks are
    `done`, including tasks linked when their leads are promoted. A failed or
    cancelled task or a parked or dropped lead halts the checkpoint with
    evidence. Resolve the blocker or revise the sequence. For a standalone
    task dependency, use `dependsOn: ['other-project#N']`.
  - No command moves a lane or sequence to another project. When a repository
    is replaced, `lane.put` the lane text on the successor project and set its
    sequence again there. If `project.update` refuses the move, file a papercut
    with the exact refusal.
- Lane wakeups are combined per lane and delivered to the project's planner
  thread after the state settles for about 60 seconds. Nucleus rechecks whether
  action is still needed before sending and skips notices caused by that planner
  thread's own commands. Read the evidence and ID with `lane.sequence.get`
  (`wakeup`) or MCP `attention_list` (`laneWakeups`), then acknowledge handling with
  `lane.wakeup.acknowledge [PROJECT] ID` or `lane_wakeup_acknowledge`.
  Superseded wakeups need no acknowledgement.
- A reached operator checkpoint or material-drift wakeup is a conversation for this
  planner thread (Tom, 2026-12-05). Discuss it directly with the operator here,
  with the evidence, consequences and your recommendation. Do not publish Inbox
  decision cards for check-ins. If the plan needs to change, revise it first with
  `lane.sequence.set`. Once the operator gives go-ahead, call
  `lane.sequence.authorize [PROJECT] LANE REVISION --relayed QUOTE --start-step-id
  STEP [--reason TEXT]` with their exact words. `STEP` is the step the wakeup
  reports. For material drift, also add `--drift-wakeup-id ID` from the wakeup.
  The grant passes the checkpoint or resumes the stage, then authorizes the next
  segment. A go-ahead that names another step is refused, so a retry cannot pass a
  later checkpoint.
- Only on the operator's instruction, grant or revoke a go-ahead with
  `lane.sequence.authorize` or `lane.sequence.revoke [PROJECT] LANE REVISION
  --reason TEXT [--relayed QUOTE]`. A planner relay must quote the operator's
  exact instruction to pass an operator checkpoint.
- `lane.sequence.handoff` and MCP `lane_checkpoint_prepare` are retired and
  refuse. `lane.checkin.answer [PROJECT] ID OPTION --reason TEXT` answers only
  older Inbox check-in decisions, whose `checkin.id` appears on a pending
  decision. MCP exposes no authorization, revocation or check-in-answer tool.
  The Project Plan and Roadmap show a lane waiting at a checkpoint or halted for
  drift. See
  [Spec 074](../../docs/knowledge/specs/074-lane-sequencing.md#check-in-and-re-authorization)
  for the fences and recovery rules.
- Group parallel lanes under a scope-bound milestone (`milestone_qa`, `release`,
  or `checkpoint`) using `milestone.list`, `milestone.get`, `milestone.add`
  (JSON on stdin with `--request-id`), `milestone.edit`, `milestone.lane.add`,
  `milestone.lane.remove`, `milestone.activate`, `milestone.reopen`,
  `milestone.cancel`, `milestone.close`, `milestone.wakeups`, and
  `milestone.wakeup.acknowledge` (or MCP `milestone_*` and `attention_list`).
  Assemble and edit scope in `draft`, then `milestone.activate`. Once all
  member lanes reach `done` (and any lane sequence finishes), the barrier
  starts automatically: `milestone_qa` and `release` pin `origin/main` and run
  report-only Milestone QA (`milestone-qa.md`), while `checkpoint` (and
  `release` after green QA) enter `check_in` and wake the project's planner
  thread for direct operator–planner conversation (no Inbox `planning_decisions`
  card). Record explicit operator confirmation with `milestone.close [PROJECT]
  ID REVISION --outcome release_approved|checked|held|redirected --reason TEXT`
  (`--outcome` is required for `release` and defaults to `checked` for
  `checkpoint`; use `--relayed QUOTE` when quoting chat), and acknowledge handled
  wakeups with `milestone.wakeup.acknowledge [PROJECT] ID`. Settlement wakes the
  planner with outcomes, open papercuts, and `next`-horizon lanes to propose
  the next milestone. See [Spec 075](../../docs/knowledge/specs/075-milestones.md).
- Use one batch task for a highly repetitive sweep across hundreds or
  thousands of items in one repository. For ordinary work, keep one task per
  item. A batch uses one brief and a separate manifest, split into bounded
  waves across at most 32 shards, which limits branches and PRs. See
  [Spec 073](../../docs/knowledge/specs/073-batch-tasks.md).
- Configure it with `queue.batch` in the brief front matter:

  ```yaml
  queue:
    complexity: low
    batch:
      shards: 4
      waveSize: 10
      rotateEveryWaves: 5
      reviewMode: final # or wave
      exceptionSweep: {enabled: true}
  ```

  `shards` is 1–32 (default 1), capped by distinct shard groups; `waveSize` is
  1–250 items per wave (default 10); optional `rotateEveryWaves` rotates child
  threads after that many completed waves. `reviewMode` defaults to `final`
  (review each shard PR once) and can be `wave` (review each wave before
  continuing). `exceptionSweep` defaults to enabled and may set `complexity`
  and `profileRequest`. A `queue.batch` brief requires a manifest; a manifest
  without `queue.batch` uses these defaults.
  Batch settings and items cannot be amended, and batches cannot be
  report-only or review-entry tasks.
- Admit with `nucleus task.add [PROJECT] --manifest PATH`, sending the brief on
  stdin. Each JSON manifest has `version: 1` and a nonempty `items` array;
  every item needs a unique `id` and JSON `payload`, while optional `shardKey`
  keeps related items on one shard. MCP `task_add` takes the same object in
  `manifest`.

  ```json
  {"version":1,"items":[{"id":"docs/a.md","shardKey":"docs","payload":{"path":"docs/a.md"}}]}
  ```
- Read aggregate batch and per-shard status with `nucleus next REF`. Steer one
  shard by the zero-based index shown in `next` with
  `nucleus answer REF --shard INDEX accept HEAD REASON` or
  `work TEXT`, `nucleus move REF PHASE --shard INDEX`, and
  `nucleus recheck REF --shard INDEX --version VERSION`. MCP `task_answer`,
  `task_move` and `task_recheck` take the matching `shard` index.
- When enabled (the default), the exception sweep retries failures once.
  Remaining failures, or failures when the sweep is disabled, raise
  `BatchExceptions`. Answer `accept HEAD REASON` to proceed with exceptions
  recorded in the final report, or `work TEXT` to give guidance for one more
  finite retry. Set `queue.batch.exceptionSweep.enabled: false` to skip the
  sweep. Skipped items are recorded and do not block completion.
- List leads and papercuts with `item.list`. Use `item.add`, `item.edit`,
  `item.park`, `item.drop` or `item.reopen` to maintain them. Reopen a parked or dropped item with `item.reopen [PROJECT] ID [--note NOTE]`; a due revisit stays parked until reopened. Promote approved work with
  `item.promote [PROJECT] ID`. Use `--repository OWNER/REPO` to select a
  repository explicitly. A lead carries its complexity in the brief.
  Promoted task and thread titles come from the brief’s YAML `title:` or
  first `#` heading; promotion fills a missing `title:` from the lead title.
  Supply `--complexity` when promoting a papercut. When you receive an item
  assessment message from the board, assess the lead or papercut and record the
  outcome on the item: drop it with the right disposition and reason
  (`nucleus item.drop [PROJECT] ID --disposition completed|deprecated --reason "…"`)
  if it is stale, already done or no longer wanted (a promoted item only once
  its linked task is Cancelled); otherwise write or update
  the brief and dispatch it (`nucleus item.edit [PROJECT] ID TITLE` on stdin,
  then `nucleus item.promote [PROJECT] ID [--complexity LEVEL]`).
- Only when the user has asked for it, archive or restore a project with
  `nucleus project.archive PROJECT --reason TEXT` or
  `nucleus project.restore PROJECT --reason TEXT`, naming its key or name.
  Archiving hides the project and keeps its planning and task history.
  `plan.get`, `item.list` and `decision.list` still read it by name; planning
  changes and new work are refused until it's restored. A thread in the archived project loses
  planner access, so another project's planner or the operator restores it.
- Only on the operator's instruction, use `nucleus projects.get` to read the
  project IDs and `settings.revision`, then run one of these commands from a
  verified planner thread in an active project.
  - `nucleus project.update PROJECT REVISION --reason TEXT` reads one complete
    entry from `settings.value.projects` on stdin. Keep the existing repository
    entries in order. To re-register an explicitly removed origin, append its
    `origin`, absolute `path` and `base`. Nucleus verifies its T3 checkout
    on planner first contact or dispatch.
  - `nucleus project.reassign ORIGIN DESTINATION REVISION --reason TEXT` moves
    a registered `owner/repo` to an active project by ID.
  - `nucleus project.clear-planner PROJECT REVISION --reason TEXT` clears the
    project's message preference by ID and keeps its claim history.
  - `nucleus project.remove-preview PROJECT` reads open tasks, checkout cleanup and the
    confirmation digest, and `nucleus project.remove PROJECT DIGEST --reason TEXT`
    confirms removal of the project and its planning records while binding the
    confirming planner and reason to the removal receipt.

  Use `--help` for arguments. On a conflict, read `projects.get` (or
  `project.remove-preview`) again and check whether the instruction still
  applies. On another failure or a lost answer, check `projects.get` and
  `nucleus planner.actions` before retrying. Use a reason that is safe for
  other controllers to read.
- Only when the user has asked for it, change Dispatch settings from a planner
  thread in an active project. Read the revision and values with
  `nucleus dispatch.get`, then pipe a JSON object naming only the fields to
  change to `nucleus dispatch.set REVISION --reason TEXT`, such as
  `{"totalSlots":24,"heavySlots":4}`. Fields are `mode` (`running`, `held`,
  `paused` or `stopped`, which ends running turns), `usage` (`low`, `normal`,
  `high`, `extra_high` or `maximum`), `usageUntilMs` (a time or `null`),
  `heavySlots`, `totalSlots`, `projectDefaultSlots`, `projectSlotOverrides` (by
  project key; send the whole map), `threadRetentionDays`,
  `threadRetentionIntervalHours` and `plannerModel`. After a conflict, read
  again and check the change still applies. After any other failure or a lost
  answer, check `dispatch.get` and `nucleus planner.actions` before retrying. An
  `incomplete` Stop was saved but didn't reach every run at the time. Nucleus
  keeps retrying; repeat the command to check it. Recorded outcomes never
  change.
- Only when the user has asked for it, update Hosts or Storage settings from a
  planner thread in an active project. Read `settings.revision` and current
  active vs proposed values with `nucleus hosts.get` or `nucleus storage.get`,
  then pipe a JSON object naming only the fields to change to
  `nucleus hosts.set REVISION --reason TEXT` (field `t3`: `null` or
  `{"endpoint","credentialRef"}` with a loopback HTTP/HTTPS URL and an
  environment key, never a raw secret) or
  `nucleus storage.set REVISION --reason TEXT` (fields `enabled`, `placement`
  `"internal"` or `"barge"`, `workRoot`, `scratchRoot`, `buildsRoot`, `logRoot`
  and `retention`). Both stage changes for the next start without altering the
  running process's active endpoint or pinned roots. After a conflict or lost
  answer, check `hosts.get`/`storage.get` and `nucleus planner.actions` before
  retrying.
- Only on the operator's instruction, revoke all paired board sessions,
  pending links and codes. Read `nucleus board.revoke-preview`, then run
  `nucleus board.revoke REVISION --reason TEXT` from a verified planner
  thread in an active project. Keep credentials and pairing material out of
  the reason. After a conflict, failure or lost reply, check
  `nucleus planner.actions` before reading a fresh revision or retrying.
- Manage named MCP client tokens as an operator with `nucleus mcp.token.create NAME`
  (prints the token once), `nucleus mcp.token.list` and
  `nucleus mcp.token.revoke ID_OR_NAME`, or in Board Settings → MCP Tokens.
  External HTTP clients connect to the loopback `/mcp` endpoint with a Bearer
  token; local stdio clients run `nucleus mcp` with `--token`, `--token-env VAR`
  or `NUCLEUS_MCP_TOKEN` and `--endpoint`.
- On the operator's instruction, read Profiles with `nucleus profiles.get`
  and use `nucleus profiles.set REVISION --reason TEXT`. Pipe a JSON object
  with `profiles`, `pausedGroups` or both. Each supplied list replaces the
  whole list. Use `nucleus profiles.pause GROUP UNTIL_MS --reason TEXT` for a
  known provider reset and `nucleus profiles.pauses` to read current deadlines.
  After a top-up, use `nucleus profiles.clear-pause GROUP EXPECTED_UNTIL_MS
  --reason TEXT` only for a group listed in `fallbackGroups`, with its exact
  deadline from `limitedGroups`. Times are Unix milliseconds. After a conflict
  or lost reply, check the current settings or deadlines and
  `nucleus planner.actions` before retrying. Keep sensitive data out of reasons.
- Send an approved brief on stdin to `nucleus task.add [PROJECT]`. For a sweep
  from a scratch thread, run `nucleus task.add PROJECT` with each project's brief.
  Verified planners can use `task.add` and `item.promote` in any active project
  with a registered repository and matching T3 checkout. Nucleus binds that
  checkout on dispatch if needed. A single registered repository can be
  selected by default. Use `--repository OWNER/REPO` when the destination
  is ambiguous. Send to planner is available when the item needs assessment.
  Direct admission through `task.add` requires `queue.complexity` in the
  brief front matter. This example uses medium.

  ```markdown
  ---
  queue:
    complexity: medium
  ---

  # Brief title

  State the change and its acceptance checks.
  ```

  Declare how much of the host the task takes with `queue.weight`, separate from
  complexity. Every run counts toward the total, reviews included. Heavy work
  has its own cap. Light and normal schedule alike. See
  [Spec 070 ruling 68](../../docs/knowledge/specs/070-small-engine.md#rulings) for how free slots are shared.

  - `light`: docs, planning, briefs, text or small config changes; no build beyond
    a docs check.
  - `normal`: code changes with scoped checks and tests; the default.
  - `heavy`: full or milestone test suites, multi-crate Rust builds, VM or
    container stacks, release builds, anything that runs Effigy's managed stack.

  Completion notices arrive by default: the dispatching thread gets one queued notice when the task reaches Done or Cancelled, after its current turn. Set `queue.notifyOriginOnCloseout: false` on admission or amend to turn them off.
  Set `queue.priority: promoted` under `queue` at admission only to dispatch ahead of normal tasks when slots free (brief amendments cannot change `queue.priority`; use `promote` or `demote` instead).
  Add `dependsOn: ['repo#42']` under `queue` when a task has prerequisites.
  To let the worker notify a dependency's planner, set
  `queue.workerNoticeProjects: [dependency-project-id]` on admission. Supply up
  to four project IDs, unambiguous names or registered repositories. Nucleus
  saves their registry IDs at admission. Use IDs to keep routing through renames.
  To put a task on a specific or stronger model, add a profile request under
  `queue` with the profile ID from Settings → Profiles and a reason:
  `profileRequests: {worker: {profileId: ID, reason: "why", required: true}}`
  (`reviewer` works the same way). `required: true` makes it the profile used,
  never a hint. A Frontier profile is used only this way, with a reason, and
  applies directly at the Low, Normal and High usage levels (Spec 052).
  Nucleus prefers different models for work and review and honours required
  requests even when they share a model. The task view and `next` show shared
  models (Spec 070 ruling 64).
  On a running task, `amend` the brief, then `move REF working` with no
  `--instruction`. Raising `queue.complexity` by amend moves a retained worker up a tier on its next run if its profile falls below the new start bracket. Use `profileRequests` to pick an exact profile.
  `task.add` resolves those references before dispatch can start.
  Set `queue.mergeHold: true` with a nonblank `queue.mergeHoldReason` to wait
  for a named condition after work, review and required checks finish.
  The task's planner or the operator lifts the hold with `nucleus release REF`.
  That is the planner who placed it or the task's responsible planner: its origin
  thread while routable, otherwise the project's claimed planner.
  Only when the operator has asked for it, a verified planner in an active
  project may release or amend an operator-owned merge hold using the current
  `version` and `mergeHold.id` from `nucleus next REF`:
  `nucleus merge-hold.release REF --version N --hold-id ID --reason TEXT` or
  `nucleus merge-hold.amend REF --version N --hold-id ID --reason TEXT [--brief-version V]`
  (reading the replacement brief from stdin). Standard task holds, planner-owned
  merge holds, and review, merge and Dispatch gates stay unchanged; check
  `nucleus next REF` and `nucleus planner.actions` after an uncertain failure
  before retrying.
  Submission rejects unknown `queue` keys by name. An amendment may keep or
  remove an existing legacy key. Adding a key or changing its value requires
  a supported key.

  For review entry, use `--review PR_URL HEAD` with the exact full head.
  Declare the author models yourself at submission with
  `--author-declaration FILE`. Never ask the operator for them or to confirm
  them. While the entry is unlaunched, you may declare later with
  `nucleus declare-author-models REF FILE`; `--relayed "<his exact words>"`
  optionally quotes what the operator already said. The JSON object contains
  `models` (concrete `provider/model` names), `githubAuthor`, `authoringSystem`,
  `attestedBy` and `provenance`; Nucleus records you as the attester. Without a
  declaration, Nucleus reads commit co-author trailers, and the review launches
  either way. Choose the repository explicitly when required.
  For audits and assessments, add `reportOnly: true` under `queue` alongside
  `complexity`. A lane is optional. Without a lane the worker sends its
  findings as text, the task finishes as Done, and the findings reach the
  dispatching thread. To close an audit already admitted as ordinary work,
  use `nucleus done REF --reason TEXT` as its planner or the operator.

  For milestone QA or another report that belongs in a lane, use these fields.

  ```yaml
  lanes: [qa]
  reportOnly: true
  reportLane: qa
  ```

  Use your delivery lane in both places. A run ticket lets `lane.get` read
  only the report-only task’s delivery lane. To give a worker lane text, set
  `laneDocuments: [design]` under `queue`. Each run pins the document version
  in its prompt and writes a read-only copy in run scratch.
  Pin the published commit with
  `task.add --planning-commit HEAD` and keep the record and log keys in that lane.
- Use `tasks`, `task REF` and `history REF` for reads. Start task decisions with
  `next REF`, using the public reference from the board, such as `'repo#42'`.
  Follow its wait and command preflight. With the version from `next`, use
  `set-dependencies` before dispatch or `set-prerequisite-wait` after dispatch.
  See the [prerequisite commands](https://github.com/inflatable-cookie/nucleus/blob/main/docs/knowledge/specs/070-small-engine.md#commands)
  for references and how to clear a wait. Use `watch REF` to receive one queued
  completion notice when a task you did not dispatch (such as a dependency or a
  task in another project) reaches Done or Cancelled, and `unwatch REF` to stop.
  Watching a finished task returns its outcome at once without subscribing;
  `next` has two watcher-only paths. A run ticket (`--ticket`,
  `NUCLEUS_TICKET` or `NUCLEUS_CONTINUATION_TICKET`) reads watcher status
  directly. With a T3 caller, it tries project-scoped `next` first and falls
  back to watcher status only when that request returns HTTP 400, 401, 403 or
  404. A verified cross-project planner can still receive task commands when
  authorized. Watcher-only status is `{reference, title, phase, watchers:
  {count, watching}}`; it includes no wait detail or owner commands. Use `watch`
  or `unwatch` to manage your own subscription.
  `next REF` shows the watcher count and whether you are watching. `move`, `answer`, `cancel`, `amend`,
  `hold` and `release` act on the task. After a repair, use `recheck REF --version N`
  when Next offers it. Use `promote REF --version N` or `demote REF --version N`
  on a queued or capacity-waiting task to move it between Promoted and Normal order. The task's planner answers its work and
  retry questions and approves allowance extensions by default, including
  beyond twice the original allowance. Any verified planner may use `complete`
  to accept the exact report version and lane artifact on the operator's
  instruction ([Spec 070 ruling 78](../../docs/knowledge/specs/070-small-engine.md#rulings)).
  The operator owns review-entry acceptance without an exact-head approving
  review, and the question about a merge GitHub never answered. On the operator's
  instruction, a verified planner may answer these Inbox decisions as below.
- Use `nucleus checkout.cleanup` to list open checkout obligations you own and
  `nucleus checkout.cleanup REF` to read a task's checkout location, reason
  and current resolution. Inspect retained work. If you handle the files
  yourself, record what happened with
  `nucleus checkout.dispose REF --obligation-id ID --reason TEXT --retained-at LOCATION`.
  Use the `obligationId` from the read, and pass `--removed` in place of
  `--retained-at LOCATION` once the files are removed. An acknowledgement
  leaves cleanup open. These commands also work for obligations you own in
  archived projects. See the [checkout contract](../../docs/knowledge/contracts/orchestration.md#terminal-workspace-cleanup).
- Ask the operator with `decision.add [PROJECT] QUESTION --option id=label`
  and repeat `--option` for each choice. Keep the context, consequences and
  recommendation with the question. `decision.list --pending` reads open
  decisions. Inbox requests and operator decisions belong to the operator.
  When the operator instructs you to answer an Inbox decision, use
  `decision.answer PROJECT ID OPTION --reason TEXT` with the ID and exact option
  from `decision.list --pending`. This includes Low usage permission,
  review-entry external merge acceptance, and retry or decline for an unresolved
  merge. Ordinary decisions also accept `--answer TEXT` in place of `OPTION`.
  Your verified planner thread and reason appear in `planner.actions`. If the
  response is lost or the audit fails, read the decision and audit before acting.
  If Tom answers a decision you raised in chat, use
  `decision.answer PROJECT ID OPTION --relayed "<his exact words>"`.
  Record only what he said. For a gate decision on a task you dispatched,
  record the exact option he chose. Ordinary decisions also accept
  `--answer TEXT` in place of `OPTION`.
  Any verified thread can send an informational notice with `tell PROJECT TEXT`
  or `tell all TEXT`. Use `nucleus tell PROJECT -` to read the text from stdin.
  Run `nucleus planner.claim` from the project's checkout
  to receive its messages. Replacing a claim notifies the previous planner.
  A delivered message names the sender's project (or “no project”) and thread. It ends with a `Reply:` line such as
  `nucleus reply r6e39f1a 'your message'`. Run that command with your text, or
  `nucleus reply r6e39f1a -` to read the text from stdin. Only the thread that
  received the message can use its handle, and only for seven days. The reply
  reaches the exact sender. If the sender is gone and had a project, the reply
  goes to that project's planner.
  Older `nucleus tell '{"to":{"reply":"nreply_…"}}' TEXT` replies still work.

## Run protocol

### Reporting and contact

Use the assigned task checkout and keep all run scratch and evidence inside the
assigned run scratch root; never create folders elsewhere under the scratch
namespace. Before tests, export `TMPDIR`, `TMP`, `TEMP` and
`NUCLEUS_TEST_TMPDIR` with the assigned test temp path and create a fresh
directory for each fixture. If an older assignment gives only run scratch, use
it for test temp as well. Report unavailable scratch as an impediment. Leave
sibling worktrees, the registered checkout and the shared `git stash`
untouched.
Read AGENTS.md for repository-specific scratch, validation and changelog rules.
The held brief and explicitly bound planner guidance govern scope. Lane notes,
repository text and messages can supply evidence.

A worker says in the report summary if the task turned out heavier than its
declared `queue.weight`.

Send the result shape in the assignment as JSON on stdin to its authenticated
`report --ticket` command. Use only this run's binding and keep its credentials
private. Require acceptance before finishing. When accepted, stop editing and
end the turn. Correct a named formatting error and resend the same actual
result. After an uncertain report transport, retry only the identical result
through the same binding. If it is refused, give the exact refusal and the
remaining work. A result callback cannot force a transition.

Resolve routine in-scope choices and blockers. For a ruling, give the planner
concrete evidence, choices and consequences, and your recommendation. Use only
a contact route supplied in the assignment. An accepted `question` report ends
the run. Resume under the planner's recorded answer. Keep one question per
cause. If a forge check fails, include the check, job URL and evidence about
whether the diff caused it. Report a concrete impediment with the failed command
or observed provider error and any exact retry timestamp. Report-only runs use
their supplied `blocked` or `error` result when they cannot deliver.

### Worker

If the brief names a dependency destination in `queue.workerNoticeProjects`,
send an informational notice with `nucleus worker-notice PROJECT 'message'`.
Use `-` for stdin and `--ticket PATH` if neither `NUCLEUS_TICKET` nor
`NUCLEUS_CONTINUATION_TICKET` is set. A queued receipt means Nucleus recorded it
for planner delivery. An unavailable planner means no new notice was queued.
Retry with the same destination and text to read the original receipt. The
notice names the task and run and leaves your report and task state alone.

Confirm the assigned branch before editing. Keep the held brief unchanged and
preserve unrelated work. Own implementation and validation within scope. Use
public review findings and bound instructions for revisions. When resumed
because the base moved, update the branch with the current base (rebase, or merge it when the brief says not to rebase), run the project's named
pre-merge check when the instruction includes one, report its result in the PR
and summary, and push the same PR branch for fresh review. Continue on the
existing task branch and PR. Continue unfinished work in the same checkout. Ask the
planner about a failure you cannot resolve, missing access or a scope decision. For a new PR, give the assigned head and base
explicitly and use the supplied task-number title. Put material decisions and
review evidence in the PR without exposing credentials or local paths.

Observe the remote branch or PR before retrying an uncertain write. Recheck the
clean checkout and the real open non-draft PR at the exact pushed head before
reporting `work`. After a review requests changes, report a pushed head different
from the reviewed head. If the revision needed no code change, including after a
review that says no code defect, report the unchanged head with
`"code_changed": false` inside `work`. After a gating check failure that your diff
did not cause, rerun the checks and report the unchanged head with the same field
once none is failing. Never send `false` after changing code. The summary doesn't
count as that declaration. A conflict or moved base still needs a new head. On
other resumes that only add proof or correct the PR description, report the
unchanged head. Describe every unchanged head's update in the summary.
If sent a read-only identity check, report the observed identity
from that branch and PR. Push finished authorized work before reporting a blocker
when possible. Nucleus owns review routing, merge and cleanup.

For report-only work, keep the checkout clean and deliver without a commit or PR.
Without a delivery lane, send `report_ready` with a headline and summary of
your findings. With a delivery lane, run the brief's checks at the pinned commit,
save each settled slice through the assigned lane commands, and preserve existing
content. Re-read after a concurrent edit. Report `report_ready` with the returned
lane key, version and digest.

### Reviewer

Exercise your own judgment within the current brief. Your assignment flags
any author model you share. Never read the worker's private transcript. Review
the assigned exact head using the pinned checkout, public PR and comments,
author evidence and recorded earlier verdicts.
Read the named inputs yourself, inspect the diff and run the covering checks.
On re-review, read the current PR description from the forge, even if the head
is unchanged. Verify each claimed fix and reconsider affected subjects. Pending
checks are not a finding: the merge gate handles them, so judge the code at the
head. Set `no_code_defect` on a `changes` report only when no finding needs a
code change. Required proof must be sufficient for approval. Treat live-store counts as planner
evidence and name any remaining planner check.

Keep the pinned checkout clean and leave tracked files, branch and PR unchanged.
Use check-only formatting selectors when reviewing; formatting commands must not
write to the checkout.
PR review target: 8. Approve a sound PR with no bugs and list minor gaps as
non-blocking suggestions. Request changes for a bug, a missing failure-path
test, a misleading description or an unmet brief requirement. A brief can set
another target. Nucleus publishes the review, so never post one yourself.
Report `approve` or `changes` through the assigned route at the assigned head,
with concrete findings, locations and impact. Open the summary with the score
line (`8/10, target 8: …`) and label findings `issue (blocking):` or
`suggestion (non-blocking):`, as the `pr-etiquette` skill describes. An unfinished review earns no
verdict. If asked to recover a missing callback, report only your own same-head
findings and the checks you actually performed.
