# Milestone QA

Status: active
Audience: planners, operators

Milestone QA is an ordinary report-only Nucleus task that runs a repository's
own milestone selectors against one pinned commit and delivers a qualification
record. The repository runner executes the selectors and retains their evidence.

The runner-neutral procedure is the Northstar milestone-qa skill; this file
holds only what Nucleus adds — the task shape, the export path and where to read old runs.

## The task

One task per qualification. Its brief names the delivery lane with
`queue.reportLane` (which implies `queue.reportOnly: true` and attaches that
lane to the task) or sets `queue.reportOnly: true` directly. It gets no
PR, no branch to merge and no reviewer. The worker's workspace is disposable, so
nothing the record depends on may live there. The Rust engine grants the run
ticket write access only to the delivery lane, plus read-only access to any
pinned baseline lane the brief names with `queue.baselineLane`. A brief without `queue.reportLane` can
use its sole attached lane. If it attaches more than one, the planner must name
the delivery lane (Nucleus planner, 2026-11-24). A report-only brief without
`queue.reportLane` or an attached lane runs as a text report (see the
[orchestration contract](orchestration.md#pr-identity-from-reports)); milestone
QA always uses a delivery lane.

Scope and selectors come from the repository, never from this file: read
`effigy.toml` (`effigy tasks`, `effigy --json --plan <selector>`) and
`AGENTS.md`. The Rust selectors cover the workspace. The TypeScript test slice
covers the active entries in `scripts/active-tests.json`.

Before the Rust `engine:nextest` slice, run `npm ci` in the repository root.
The `nucleus-service` mounted-board tests import `jsdom` and check that it
resolves before launching their Node fixtures. When it is missing, they fail
with `run npm ci in the repository root first`; the test harness does not
install dependencies.

## Pin the revision

Record the exact commit before running anything, and refuse a moving tip or a
dirty tree:

```sh
git fetch origin main
git rev-parse origin/main          # the SHA every slice below is recorded against
```

Run from a clean checkout of that SHA (a detached worktree or fresh clone), not
the registered checkout and not the repository's integration checkout.

On the Rust engine, `task.add --planning-commit <sha>` checks the requested pin
against the published integration tip. The registered repository must already
have the commit available to Git and its tracked files must be clean. Admission
refuses index flags that hide tracked edits, including assume-unchanged and
skip-worktree. The worker's allocated checkout starts at the recorded pin.

## Run each slice under a durable run key

Effigy names every run, and a run started with `--run-id` keeps a log another
session can read. One slice per key, so a slice that never ran is visibly
missing rather than folded into an aggregate:

```sh
effigy --run-id "qa-<sha7>-engine-fmt" engine:fmt
effigy --run-id "qa-<sha7>-release-test" release:test
effigy --run-id "qa-<sha7>-engine-deny" engine:deny
effigy --run-id "qa-<sha7>-engine-machete" engine:machete
effigy --run-id "qa-<sha7>-engine-check" engine:check
effigy --run-id "qa-<sha7>-engine-clippy" engine:clippy
effigy --run-id "qa-<sha7>-check" check
effigy --run-id "qa-<sha7>-docs" qa:docs
effigy --run-id "qa-<sha7>-northstar" qa:northstar
effigy --run-id "qa-<sha7>-engine-nextest" engine:nextest
effigy --run-id "qa-<sha7>-engine-doc-test" engine:doc-test
effigy --run-id "qa-<sha7>-qa-engine-scripts" qa:engine-scripts
effigy --run-id "qa-<sha7>-test" test
```

These are the slices of `effigy qa`, in its order; `effigy.toml` `[tasks.qa]`
owns that list, so re-read it when the board changes.

`effigy run status <key> --json` and `effigy run logs <key>` re-read a slice's
state, exit code, cleanup and retained log by key after a turnover. Copy a log
out with `effigy run logs <key> > <scratch>/<key>.log` when the record needs the
text, and keep the key in the record either way: the key is the durable handle,
a scratch copy is not.

Other runners follow the same shape: the milestone-qa skill's steps 2 to 4 name
what a run must expose (pinned SHA, declared scope, per-slice exit and counts,
retained handle).

## Export as each slice finishes

Write each slice into the task's lane document as soon as it settles, using the
run-ticket form of `lane.put` with the version you last read. The lane document is durable,
versioned and digest-fenced, so a worker that dies mid-milestone leaves every
finished slice behind and its successor re-runs only what is missing. Keep
evidence that outlives the run in the lane or runner logs.

The Rust engine's worker prompt supplies the run-ticket forms of `lane.get`
and `lane.put`. Read the document and its version, send the updated Markdown
with that version, and keep the artifact returned by the edit. If another
writer advances the lane, re-read it before applying the next slice.

Each entry carries:

- the pinned SHA and the selector's declared scope;
- the slice and its exact selector or command;
- the run key, exit code and the test counts the runner printed;
- the retained log path or key, and any output cap that truncated it;
- execution or cleanup faults kept apart from the test result.

## The record

The delivered record answers the milestone-qa skill's step 4 in one place:
revision and scope; selectors and coverage, including any declared selector that
was skipped or not reached; `pass`, `fail` or `incomplete` with the runner's own
exit status and counts; execution and cleanup faults named separately; and the
logs plus durable run keys.

Include a machine-readable YAML block (as document frontmatter or a fenced
````yaml` block) with a `verdict` line (`pass`, `fail` or `incomplete`), the
pinned commit `pinSha`, a `slices` block, and a separate `faults` list so
Nucleus can verify the task’s pin and evaluate the verdict:

```yaml
pinSha: "<full-40-char-sha>"
verdict: pass # pass | fail | incomplete
slices:
  - selector: "engine:fmt"
    runKey: "qa-<sha7>-engine-fmt"
    exitCode: 0
    counts: "1 passed, 0 failed, 0 skipped"
    log: "effigy run logs qa-<sha7>-engine-fmt"
    failing: false
faults: []
```

Each slice carries all six of `selector`, `runKey`, `exitCode` (an integer),
`counts`, `log` and `failing`, and the record carries `faults`. `failing` is
`true` whenever `exitCode` is not 0. Record execution or cleanup faults in
`faults` apart from `slices`.

Nucleus checks this before it accepts the record. `report_ready` and `done`
refuse a lane artifact for a milestone's QA task when the block is unreadable,
names another pin, or any slice lacks one of those fields; the refusal names the
slice and field so the worker can fix the lane and report the new artifact. A
`pass` verdict over incomplete evidence evaluates as `incomplete`, never `pass`.

The generated brief carries this schema inline, so it does not depend on this
file existing in the repository under test.

An infrastructure, log or teardown fault never overwrites a recorded test
result, and never turns an unfinished scope into a pass: unproved scope stays
`incomplete`. File repair work from a failing slice only once it is proven a
product or test regression at that SHA, naming the SHA, the slice and the log.

## Report

Report `report_ready` with `artifact: {key, version, digest}` for the lane
document version holding the record. Any verified planner may accept that exact
artifact with `done` on the operator's instruction
([Spec 070 ruling 78](../specs/070-small-engine.md#rulings)). The command
requires the current task version, exact artifact and a reason. The CLI sends
`done: {version, artifact: {key, version, digest}, reason}`; the stored
acceptance records the accepting authority and reason. Ordinary-work completion uses the same command without a report version under
[Spec 070 ruling 71](../specs/070-small-engine.md#rulings).

```sh
nucleus done REF \
  --version TASK_VERSION \
  --lane LANE_KEY \
  --artifact-version ARTIFACT_VERSION \
  --digest DIGEST \
  --reason 'Accepted on the operator’s instruction'
```

To request more work, pass the task reference, the phase `work` and an instruction.

```sh
nucleus move 'repo#42' work --instruction 'Rerun the incomplete slice and update the lane record.'
```

A report-only task starts no reviewer and no blocker escalation. On the Rust engine, task detail shows the
delivered artifact when the report carries one. Completion is valid only for a
lane-backed report at Report ready: it takes the exact delivered artifact
version even if the lane has since advanced, and task detail offers Complete
only then. Return to work (`move_work`) is projected more widely: `next`
offers it for Report ready, Blocked and Error reports, including text-only
failures with no artifact, and task detail shows Return to work wherever it
is projected. The synchronized
T3 shell must show the bound worker idle with no running turn or outstanding input.
Checkout retirement checks writers and Git publication separately.

## Legacy history and upgrades

New qualifications are report-only tasks. The lane document version records the
result and Effigy run keys locate the logs. The retired TypeScript engine kept
a separate QA store and schedules. Its [historical reads and retention
policy](https://github.com/inflatable-cookie/nucleus/blob/737246d22/docs/knowledge/contracts/milestone-qa.md#legacy-history-and-upgrades)
remain available for interpreting older records.
