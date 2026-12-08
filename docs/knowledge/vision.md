# Nucleus

Owner: operator and planner

Nucleus carries approved coding work through dispatch, independent review,
exact-head merge and closeout. A small Rust engine owns task state and
delivery ([Spec 070](specs/070-small-engine.md#rulings)). T3 is the only host:
each task is one ACP session, and its worker and reviewer run as child threads
under it. A local browser board and the `nucleus` CLI give the operator and
planners control over dispatch, projects and settings. The Nucleus skill
belongs to this repository, so Northstar can guide work without depending on
an agent host.

The task's planner resolves questions about the work. The engine reconciles
mechanical failures against evidence and preserves uncertain sends. Planning
documents do not grant execution authority.

## Frontier profiles

At Low, Normal and High, planners request Frontier for a specific task and
role with a reason. The request applies on the role's next run (Tom,
2026-11-22). See [Spec 052](specs/052-usage-level.md).

## Questions go straight to the planner

A task's question goes directly to its planner; there is no intermediate
ladder ([Spec 070 ruling 2](specs/070-small-engine.md#rulings)). An answer
resolves the problem: it applies an available action or names what the task
waits for and resumes when that arrives, without asking a second time (Tom,
2026-11-06).

## Recovery keeps work moving

Code recovers mechanical faults where existing authority and positive evidence
suffice; the recovery coordinator role is retired ([Spec 070 ruling 1](specs/070-small-engine.md#rulings)).
Otherwise the engine asks once for the smallest missing decision and resumes
the same task when it arrives, keeping unaffected work moving. Every wait has
an observable condition that ends it or a deadline with a plain cause; no step
parks a task silently (Tom, 2026-10-13). Exact-head review, task identity and
unknown-delivery reconciliation stay hard gates; a checkpoint is not approval.

## Retained reviewers review changes

Each task has a retained worker and an independent reviewer. Across revision
rounds the same reviewer checks the fixes and judges the new code at the new
exact head, reading the delta in the checkout rather than a diff supplied in
its prompt ([Spec 057](specs/057-retained-change-review.md);
[orchestration contract](contracts/orchestration.md)). A fresh reviewer is the
exception: the agent is closed or out of context, the author changed, or an
owner asks for one.

## Queued work costs nothing

Service work scales with active tasks, not with queue length (Tom,
2026-11-06). Queued waits are read from current facts; the board shows a
bounded head and counts, with the rest available in pages.

## Queue becomes Nucleus

This repository is the one system: a small Rust engine with T3 as its host
(Tom, 2026-11-02). The earlier hosts, roles and lifecycle are retired
([Spec 070 rulings 1, 2, 5 and 28](specs/070-small-engine.md#rulings)); their
history lives in the changelog and in the specs they governed.

## Nucleus wire names

The session wire is `nucleus_*`: launches register `nucleus_report`,
`nucleus_ask` and `nucleus_message`, set `NUCLEUS_*` variables, and write only
`nucleus.*` identity labels with the `nucleus` plugin value. The retired
`northstar_*` tools, `NORTHSTAR_*` variables and `northstar.*` labels are
never emitted and never accepted for a live session.

Stored history keeps its recorded names readable: an archived or terminal
thread, and a process group recorded before Nucleus, are read through the old
labels and the old process-identity marker. A split identity is refused
rather than guessed, and nothing renames what is stored. Briefs are the only
instruction route; committed handoffs are retired.
