# Open questions

The current engine rules live in [Spec 070](specs/070-small-engine.md#rulings)
and the [service boundary](contracts/service-boundary.md). This file holds
only questions with no settled owner rule. Answered questions keep a one-line
pointer to the file that now owns the answer; questions about retired code
are removed, with their history in Git.

## Who owns sibling `[sources]` materialization?

Owner: operator. [Spec 070 ruling 33](specs/070-small-engine.md#rulings)
specifies materializing task worktree sibling sources at the revisions pinned
in `effigy.toml` `[sources]`, one copy per commit, instead of linking local
checkouts. The Rust engine currently has no code implementing `[sources]`
materialization. Open: whether Nucleus still owns building this
materialization or whether Effigy or repository setup owns it.

## May a planner with no project take operator actions?

Owner: operator. Under [Spec 070 ruling 65](specs/070-small-engine.md#rulings)
a verified thread with no project is a valid controller for task, planning
and message commands. [Planner actions](contracts/service-boundary.md#planner-actions)
that take operator actions still need a thread attached to an active project.
Open: whether that last restriction stays.

## Who prepares declared bundles in task checkouts?

Owner: operator. A Nucleus-created checkout has no `.effigy` state, so a
repository whose composed manifest declares a remote `[bundle]` refuses every
selector until a worker runs `effigy bundle sync` under a brief that
authorises it. Preparation was deferred (Tom, 2026-10-24: Effigy primitive
first; keep explicit per-brief manual preparation meanwhile) because it waits
for an Effigy operation that is a network-free no-op on a current checkout,
reports a settled outcome, and recovers an unsettled attempt itself. The
design is in Git history of the [orchestration contract](contracts/orchestration.md)
(removed 2026-10-31). Open: whether Nucleus admits preparation once that
primitive exists and by which authorisation carrier, and whether Effigy takes
on the prepare-if-needed operation and in which contract. No producer task
exists.

## Who may write host-wide settings?

Answered: the [service boundary](contracts/service-boundary.md#settings-only-capacity-writes-tom-2026-10-25)
owns this rule. Settings domain writes require operator authority; planners
change Dispatch, Hosts and Storage through a
[planner action](contracts/service-boundary.md#planner-actions).

## How does a renamed repository keep its Nucleus history?

Answered: it does not move. Repository rekey was retired at the Rust cutover
([Spec 070 ruling 28](specs/070-small-engine.md#rulings)), so a renamed
repository keeps the identity its records were written under.
