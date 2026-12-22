---
name: nucleus
description: Use Nucleus to manage a project plan, lanes, milestones, leads and papercuts, dispatch approved work, inspect or steer tasks, and ask or record operator decisions.
---

## Planning

Use the installed `nucleus` from a verified T3 thread. Planning commands default
to that thread's project when it has one; name the target for work in another
project or from a scratch thread. On first contact, retry if the engine is still
verifying the thread. `nucleus <command> --help` has the exact arguments, and
`nucleus ui` prints a one-use board link. A plan or decision records intent.
Dispatch, scope changes and outward actions need their own authority.

- `plan.get [PROJECT]` reads the plan and lane documents. `plan.set [PROJECT]
  VERSION` replaces the ordered plan from a JSON array on stdin, one object per
  lane: `{"key","horizon","doneWhen","statusNote"}`, with `horizon` set to `now`,
  `next` or `later` and all four fields required. `lane.put [PROJECT] KEY
  VERSION TITLE AIM` creates or edits a lane from non-empty Markdown on stdin
  (version 0 creates; last write wins per field), and `lane.status` records its
  disposition. `lane.get [PROJECT] KEY --versions` lists retained versions, and
  `--version N` reads one back (recover by piping it to `lane.put` at the
  current version).
- A lane runway is its ordered **phases** (work) and **gates** (operator
  checkpoints such as `ui_check` or `decision`). Read it with `lane.runway.get`,
  and write it with `lane.runway.set [PROJECT] LANE`, which takes a JSON array of
  upcoming items on stdin: `{"title","type":"phase","intent"}` or
  `{"title","type":"gate","kind":"ui_check"|"decision"}`. Add `"id"` to keep an
  existing upcoming item. One phase is a group of tasks that can run together.
- `lane.phase.done [PROJECT] LANE` advances a finished phase and `lane.pause`
  stops the runway. `lane.resume` activates or unpauses it, and passes the
  current operator gate with `--relayed "EXACT WORDS"`.
- Operator gates are a conversation here, with the evidence and your
  recommendation, not Inbox decision cards. A planner quotes the operator's
  words when passing a gate.
- Dispatch a phase's work with `task.add [PROJECT] --lane LANE`. The task joins
  the lane's current phase, and a gate at the front of the runway refuses
  admission until it passes. A task without `--lane` is a standalone task and a
  valid way to work.
- Wakes arrive in this planner thread. Read lane wakeups on the running lane's
  runway or via the MCP-only `attention_list` tool (`laneWakeups`). A lane wake settles
  when you act on its lane, through any lane command or a lane-tagged
  `task.add`. There is no acknowledgement command.
- Set `queue.dependsOn: ['other-project#N']` in the downstream task brief
  to order work across projects. Use task dependencies when replacing a legacy
  `peer_work` checkpoint or `wait` gate. To continue a lane in another
  project, use `lane.put` there and build its runway there.

## Milestones

Group parallel lanes under a milestone (`milestone_qa` or `release`).
`milestone.list` and `milestone.get` show status, members and the linked QA
task. For `milestone.add [PROJECT]`, pass a JSON object on stdin with
`title`, `targetKind`, `reportLaneKey`, initial `lanes` (or `--lanes a,b,c`)
and a `requestId` (or `--request-id`). `scope` is optional.

Use `milestone.lanes add|remove [PROJECT] ID REVISION LANE` while the
milestone is open. Removal requires `--reason`. When all active members
are done and their runways are complete, Nucleus starts report-only QA
pinned to `origin/main`. After accepting the report, a pass settles a
`milestone_qa` milestone. A fail or incomplete result reopens the milestone
with the QA task linked. Planner tells and `attention_list` surface QA and
release readiness.

A passing `release` milestone waits in `ready`. Record the operator's decision
with `milestone.close [PROJECT] ID REVISION --outcome release_approved|held|redirected
--reason TEXT`. Redirect returns the milestone to `open` for follow-up.
`milestone.cancel [PROJECT] ID REVISION --reason TEXT` cancels an open milestone. See
[Spec 075](https://github.com/inflatable-cookie/nucleus/blob/main/docs/knowledge/specs/075-milestones.md).

## Items and dispatch

When a running role has been quiet for an hour, Nucleus notifies its responsible
planner once for that quiet spell. Inspect the role before using the supplied
`nucleus move` command to restart it; Nucleus does not restart it automatically.

`item.list` reads leads and papercuts. `item.add [PROJECT] KIND TITLE` and
`item.edit [PROJECT] ID TITLE` read the Markdown body from stdin. `item.park`,
`item.drop` and `item.reopen` maintain them. An item stays a backlog until
`item.promote [PROJECT] ID [--lane LANE] [--complexity LEVEL]` admits it; the task and thread
take their title from the brief's `title:` or first `#` heading. `item.promote`
and `task.add` accept `--repository OWNER/REPO` to select a repository. Workers
and reviewers file a papercut in their task's project with `papercut --ticket PATH
TITLE` and the description on stdin.

Keep the papercut backlog moving without being asked (Tom, 2026-12-08). After
each task notice, read `item.list` and, the same turn, promote each open papercut
or drop it with a reason. Ask the operator only when a papercut needs a product
decision. A repeat on the same shape still gets promoted, with a brief that
traces the root cause before it adds anything.

When the board asks you to assess an item, drop it with the right disposition
and reason (`item.drop ... --disposition completed|deprecated --reason "…"`) if
it is stale, done or unwanted, a promoted item only once its task is Cancelled.
Otherwise write or update the brief and promote it.

Send an approved brief on stdin to `task.add [PROJECT]`, with `queue.complexity`
in the front matter:

```markdown
---
queue:
  complexity: medium
---

# Brief title

State the change and its acceptance checks.
```

`queue.weight` (`light`, `normal` or `heavy`; default `normal`) declares how
much of the host the task takes. Other supported keys include `lane` or `lanes`,
`critical`, `batch`, `priority: promoted`,
`notifyOriginOnCloseout: false`, `dependsOn`, `workerNoticeProjects`,
`profileRequests`, `mergeHold` with `mergeHoldReason`, and `laneDocuments`.
`reportOnly: true` sends findings as text; `reportLane: qa` delivers them to a
lane and implies it. A report-only run's ticket reads and writes only that
delivery lane, with `lane.get` and `lane.put`, plus read-only `lane.get` for any
pinned baseline named with `baselineLane` (a lane key, `{key, version, digest?}`,
or list, pinned at admission).
`task.add` warns when the brief body says `read-only`, `report-only` or `no PR`
but leaves `queue.reportOnly` unset; the task still runs as implementation work.
`task.add --planning-commit HEAD` pins the published commit, and admission
accepts it only for a lane-backed report-only task such as milestone QA. For
review entry, pass `--review PR_URL HEAD` with the exact full head. Declare
author models yourself with `--author-declaration FILE` at submission, or
`declare-author-models` while the entry is unlaunched. A highly repetitive sweep
across one repository uses one batch task admitted with `task.add --manifest`;
see [batch tasks](batch.md).

## Tasks

`tasks`, `task REF` and `history REF` read tasks. `report.get REF` reads a delivered report and its exact lane document, if any. `idle [--hours N]` shows how
long tasks sat between role turns and on what; use it when slots are full but few
agents are running. Start decisions with `next
REF`, the public reference such as `'repo#42'`, and follow its wait and command
preflight. For batch tasks, `next` also reports `batch.shardStates` counts for
running, waiting for capacity, queued, in review, done (including cancelled),
and blocked/error shards. `move`, `answer`, `cancel`, `amend`, `hold`, `release`
and `set-dependencies` act on the task. `amend` takes the replacement brief on
stdin (`nucleus amend REF < brief.md`). Pass `--brief-version N` from `task REF`
to guard against a concurrent edit, and retry from the new version on a
conflict. Amend works on queued tasks before dispatch, so fix a mis-queued
brief in place instead of cancelling it: queue routing keys such as
`queue.weight` are amendable, while `queue.priority`, report-only delivery,
`queue.batch` and `queue.workerNoticeProjects` stay fixed at admission. Amending an operator-owned merge hold is the same
verb with the hold path: `--relayed "EXACT WORDS" --hold-version V --hold-id
ID --reason TEXT` with the replacement brief still on stdin. `--hold-version`
is the task version from `next`; `--brief-version` is the separate brief
concurrency guard, and `--version` is the deprecated alias of
`--hold-version`. `recheck REF --version N` follows a repair
when Next offers it; `promote` and `demote` reorder a queued or capacity-waiting
task. `watch REF` and `unwatch REF` control one queued completion notice.
`done REF --reason TEXT` closes ordinary work. Accept a lane-backed report
with `done REF --version V --lane KEY --artifact-version N --digest DIGEST
--reason TEXT`, using the exact delivered artifact. `stage-report` reads a
delivered report from an earlier phase in this run's lane or a recorded prerequisite (`queue.dependsOn`); role prompts list
each readable prerequisite or earlier-phase task once, on one line with its bound
`stage-report` command. The task's planner answers its work and retry questions
and approves allowance extensions. To hold a task instead of answering, use
`answer REF hold REASON`: it closes the question without waking the worker, and
`release REF --note TEXT` resumes the worker once. See the
[command list](https://github.com/inflatable-cookie/nucleus/blob/main/docs/knowledge/specs/070-small-engine.md#commands).

`checkout.cleanup` lists your open checkout obligations and `checkout.cleanup
REF` reads one record. Record what you did with the files with
`checkout.dispose REF --reason TEXT --retained-at LOCATION`, or `--removed` once
they are gone; an acknowledgement leaves cleanup open. See the [checkout
contract](https://github.com/inflatable-cookie/nucleus/blob/main/docs/knowledge/contracts/orchestration.md#terminal-workspace-cleanup).

## Questions and notices

`decision.add [PROJECT] QUESTION --option id=label`, repeated for each choice,
asks the operator; keep the context, consequences and recommendation in the
question. `decision.list --pending` reads open decisions. On the operator's
instruction, answer with `decision.answer PROJECT ID OPTION --reason TEXT` using
an exact option, or `--relayed "<his exact words>"` when he answered in chat,
and record only what he said. `planner.actions` lists recent planner actions
with their reasons and outcomes; check it after an uncertain write.

Any verified thread sends an informational notice with `tell PROJECT TEXT`,
`tell all TEXT`, or `-` for stdin. `planner.claim` from the project's checkout
receives its messages, and replacing a claim notifies the previous planner. A
delivered message ends with a `Reply:` line such as `nucleus reply r6e39f1a
'your message'`. Only the receiving thread can use the handle, for seven days,
and the reply reaches the exact sender. `reply HANDLE -` reads the reply from
stdin.

## Projects

Only when the user has asked, archive or restore a project with `project.archive`
or `project.restore PROJECT --reason TEXT`, naming its key or name. Archiving
hides it and keeps its planning and task history; `plan.get`, `item.list` and
`decision.list` still read it by name, while planning changes and new work are
refused until it is restored. A thread in an archived project loses planner
access, so another project's planner or the operator restores it.

Operator settings and registry commands (`projects.*`, `project.update`,
`dispatch.*`, `hosts.*`, `storage.*`, `profiles.*`, `board.revoke`) are in
[operator administration](operator-admin.md). Use them only on the operator's
instruction. MCP client tokens (`mcp.token.*`) are operator-only: the service
refuses a planner's call, so a planner does not create, list or revoke them.

## Runs

A worker or reviewer follows its run prompt, which carries the role steps,
reporting and contact rules, and its `report` and `worker-notice` bindings. This
skill covers planning and dispatch.

An implementation worker's run ticket reads, and never writes, the lanes its held
brief names (`lane`, `lanes` or `reportLane`), for example a quality lane's
re-read batch row, with `lane.get`. The role prompt does not list this, so read
a lane only when the brief points there. Any other lane is refused.
