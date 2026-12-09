# Working rules

Owner: Nucleus maintainers

Work reaches this repository as Nucleus tasks. The planner writes a held brief,
Nucleus dispatches a worker, an independent reviewer checks the exact head, and
Nucleus merges and closes the task out. Intent lives in Nucleus's plan (lanes, lane documents and their
order); leads, tasks, briefs, status and outcomes live in Nucleus too, never in
this repository. A lead is not execution authority. Board observations and
triage notes are not a backlog to invent from (2026-09-16).

The planner owns operator intake, planning rulings and updates to the plan
and knowledge. The engine owns mechanical reconciliation and merge. Workers
stay in their assigned task and leave merging to the engine. The worker owns
in-scope blockers and asks the task's planner through the assigned route. A blocked task remains owned until an
available command settles it or its owner explicitly disposes of it. See the
[orchestration contract](orchestration.md).

Nucleus-side defects are diagnosed against code and promoted to concrete fixes;
an existing supported recovery may settle an observation. Capacity, settings,
global-limit changes and peer planning authority remain Tom's (Tom, 2026-10-06).

## No stages

Execution is worker, one independent exact-head completion review, merge and
archive (Tom, 2026-10-06). Old stage declarations, callbacks, checkpoints and
signed outputs are evidence, never merge authority, and briefs cannot opt into
stages (Spec 043).

Nucleus must not create preparation or review churn to satisfy its own state
model. Incomplete reviewer coverage belongs to that authenticated reviewer, not
to an author revision. Disposable test evidence is never live consumer
authority, and workers never fabricate receipts, rewrite old callbacks or issue
live consumer controls to reach readiness.

## Change rules

Ready work states its boundary, acceptance proof and stop conditions. Changes
crossing persistence, concurrency, identity or public API boundaries need an
adversarial counterexample and the expected safe failure. A change that alters
what is true updates the owning knowledge file in the same PR.

A gate names the fact it protects and checks that fact (Tom, 2026-09-24).
A stored field, message string or a record's existence is evidence, not the
fact, once the two can come apart. Gate on the live check and keep the field
for identity. Match messages by structured cause, never by prefix. A refusal
needs an exit that can make its condition false; existence of a run,
completion or hold is not the thing's role or status.

Small spec or contract wording edits may go straight to `main` after
`effigy qa:docs` passes. Code and changes needing review go through a Nucleus
task and its PR. The planner can admit an approved brief directly or promote
a lead or papercut. The [Nucleus skill](../../../skills/nucleus/SKILL.md#planning)
shows both routes. Keep a submitted brief intact. Clarify in the owning spec,
or resubmit and supersede the task.

Record recurring solvable friction as a Nucleus papercut (`nucleus item.add [PROJECT] papercut TITLE`) without
making it an unplanned implementation task. Validate through Effigy; keep npm
scripts for existing package-native commands. Node builds and tests the browser board. The Rust CLI owns task reporting. No CI or release mutations are implied
by routine work.

## Review turns

Findings and checkpoints are evidence; unfinished reading never goes back to
the author as an automatic turn. Ordinary author defects use the bounded
revision budget. Pause, holds and authentic exact-head approval remain
required.

Tom's 2026-10-07 rule that further reviewer turns need operator authorization
is superseded for the Rust engine. See
[Spec 070, ruling 46](../specs/070-small-engine.md#rulings).
