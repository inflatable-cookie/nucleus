# Specs

[Spec 070](070-small-engine.md) governs the running Rust engine. Start there
for current lifecycle, authority and host behavior. The [contracts](../contracts/README.md)
and [Nucleus skill](../../../skills/nucleus/SKILL.md) give current operating
instructions. The table preserves each spec's delivery record for the
implementation it describes.

| Spec | Delivery record or current role |
| --- | --- |
| [001 — Generic repository hooks](retired/001-generic-repository-hooks.md) | retired 2026-12-11; historical hooks live in the repository-hooks contract; current merge gates live in Spec 070 ruling 13 and the orchestration contract (Merge and closeout) |
| [002 — Durable hook retry and isolated integration writes](retired/002-durable-hook-retry-and-isolated-writes.md) | retired 2026-12-11; historical hook retry lives in the repository-hooks contract; current effect recovery lives in Spec 070 (Faults) and the orchestration contract |
| [003 — Post-dispatch task disposition](retired/003-post-dispatch-task-disposition.md) | retired 2026-12-11; cancellation and workspace preservation live in the orchestration contract (Terminal workspace cleanup) and Spec 070 Commands (cancel) |
| [004 — Trusted host hook runners](004-trusted-host-hook-runners.md) | retired 2026-11-08; hooks name host tools without an approval registry |
| [005 — Nucleus lifecycle telemetry](005-queue-telemetry.md) | historical TypeScript implementation; not part of the Rust engine |
| [006 — Terminal closeout projection convergence](retired/006-terminal-closeout-projection-convergence.md) | retired 2026-12-11; historical hook closeout lives in the repository-hooks contract; engine closeout lives in the orchestration contract (Merge and closeout) |
| [007 — Reviewed-head pre-merge hooks](retired/007-reviewed-head-pre-merge-hooks.md) | retired 2026-12-11; current exact-head merge gates and worker pre-merge changes live in Spec 070 rulings 13 and 70 and the orchestration contract (Merge and closeout) |
| [008 — Bounded worker checkpoint continuation](008-bounded-worker-checkpoint-continuation.md) | retired at the Rust cutover by Spec 070 ruling 28; TypeScript implementation is history |
| [009 — Shared telemetry snapshot and metric repair](009-shared-telemetry-snapshot-and-metric-repair.md) | historical TypeScript implementation; not part of the Rust engine |
| [010 — Automatic exact-identity hook replay](retired/010-automatic-exact-identity-hook-replay.md) | retired 2026-12-11; historical exact-identity hook replay lives in the repository-hooks contract (Automatic exact-identity replay); current mechanical fault recovery lives in Spec 070 ruling 1 and (Faults) |
| [011 — Reviewer calibration telemetry](011-reviewer-calibration-telemetry.md) | historical TypeScript implementation; not part of the Rust engine |
| [012 — Durable asynchronous Nucleus operations](retired/012-durable-asynchronous-operations.md) | retired 2026-12-11; durable effects and uncertain delivery live in the orchestration contract (Durable effects and unknown delivery) and Spec 070 Faults |
| [013 — Standalone Nucleus service and thin Paseo bridge](013-standalone-queue-service.md) | implemented (TypeScript service and Paseo bridge history). The Rust service boundary owns current transport. |
| [015 — Prospective-merge pre-merge hooks](015-prospective-merge-pre-merge-hooks.md) | retired at the Rust cutover by Spec 070 ruling 13; TypeScript implementation is history |
| [016 — Live evidence before a recovery decision](retired/016-live-evidence-before-recovery.md) | retired 2026-12-11; recovery and live observations live in Spec 070 (Observations and Faults) and the orchestration contract (Durable effects and unknown delivery) |
| [017 — Review entry for externally authored PRs](retired/017-external-pr-review-entry.md) | retired 2026-12-11; Rust review entry lives in the orchestration contract (Review-entry admission and External merge), Spec 070 rulings 15, 23 and 74, and the Nucleus skill (`task.add --review`) |
| [018 — Nucleus-owned closeout and durable outcomes](retired/018-queue-owned-closeout-and-durable-outcomes.md) | retired 2026-12-11; historical Nucleus-owned closeout and durable outcomes live in the repository-hooks contract (Nucleus-owned closeout (v5)); engine closeout and terminal cleanup live in the orchestration contract (Merge and closeout), and outcome search retired with Spec 070 ruling 28 |
| [019 — Lanes](retired/019-lanes.md) | retired 2026-12-11; lane membership lives in Spec 070 Planning model and completion in Spec 076 |
| [020 — Briefs stored in Nucleus](retired/020-briefs-stored-in-queue.md) | retired 2026-12-11; brief identity and delivery live in the orchestration contract (Submission and instruction source) and amendment in Spec 070 Commands |
| [021 — Task numbers](retired/021-task-numbers.md) | retired 2026-12-11; task references and titles live in Spec 070 rulings 22 and 87 and Commands |
| [022 — Nucleus projects without manifests](retired/022-queue-projects-without-manifests.md) | retired 2026-12-11; historical project settings and the no-manifest default live in the repository-hooks contract (Project settings and the no-manifest default (Spec 022)); current merge gates live in Spec 070 rulings 13 and 70 and the orchestration contract (Merge and closeout), and milestone QA in the milestone-qa contract |
| [024 — Papercuts in Nucleus](retired/024-papercuts.md) | retired 2026-12-11; Rust items and `item.*` live in Spec 070 (Planning model) and Spec 071 (Leads and papercuts), and run papercuts in Spec 070 ruling 89 and the service boundary |
| [025 — Outcome query](retired/025-outcome-query.md) | retired 2026-12-11; historical TypeScript outcome query; outcome search retired with Spec 070 ruling 28 |
| [026 — Planning records in Nucleus](retired/026-planning-records.md) | retired 2026-12-11; Rust planning records, plan projections and project activity live in Spec 070 (Planning model), board transport and planning read failures in the service boundary, item views in Spec 071 and runways in Spec 076 |
| [027 — Multi-repository projects](retired/027-multi-repository-projects.md) | retired 2026-12-11; Rust project registry and removal preview fencing live in the service boundary (Planner actions), cleanup obligations in the orchestration contract (Terminal workspace cleanup), and multi-repository projects in Spec 070 ruling 8 and the Planning model |
| [028 — Fresh sibling checkouts](retired/028-fresh-sibling-checkouts.md) | retired 2026-12-11; historical TypeScript sibling-checkout refresh; sibling sources stay pinned per Spec 070 ruling 33 |
| [028 — Store backups](retired/028-store-backups.md) | retired 2026-12-11; historical TypeScript store record; current backups live in the file's Rust engine capture, Spec 070 ruling 17 and the restore runbook |
| [030 — Changing a task's routing without superseding it](retired/030-routing-changes.md) | retired 2026-12-11; the Rust engine has no routing-change control. Brief changes go through `amend` in Spec 070 Commands, and model overlap follows Spec 070 rulings 64 and 74 |
| [032 — Operator decisions](retired/032-operator-decisions.md) | retired 2026-12-11; Rust decisions live in Spec 070 (Planning model, rulings 18, 26 and 52) and Inbox answers in the service boundary (Planner actions) |
| [033 — Formal PR reviews under a separate reviewer identity](033-formal-pr-reviews.md) | implemented (TypeScript reference). Rust exact-head review follows Spec 070. |
| [035 — Host run scheduler (Nucleus's side)](retired/035-host-run-scheduler.md) | retired 2026-12-11; historical TypeScript host-run scheduler; the Effigy boundary lives in contract 010 (host-run-scheduling-010) |
| [036 — Operator role reassignment after worker intent](036-role-reassignment.md) | historical TypeScript implementation; not part of the Rust engine |
| [037 — Structured review findings](retired/037-structured-review-verdicts.md) | retired 2026-11-02 (Spec 058 cutover 2); verdicts stay ordinary reviewer evidence |
| [038 — Bounded uncertain-merge reconciliation](retired/038-bounded-uncertain-merge-reconciliation.md) | retired 2026-12-11; lost-merge readback, retry and operator handoff live in the orchestration contract (Lost merge responses) and Spec 070 rulings 13, 77 and 83 |
| [040 — Merge hold owners and release prompts](retired/040-merge-hold-release-prompts.md) | retired 2026-12-10 (red-pen); TypeScript hold reminders and escalation are history. Hold and merge-hold rules live in Spec 070 ruling 54 |
| [041 — Planning roadmap and lane close-out](retired/041-planning-roadmap.md) | retired 2026-12-11; roadmap read behavior lives in Spec 070 and the service boundary, planning in Spec 070, runways in Spec 076 and milestones in Spec 075 |
| [045 — Durable task worker exclusions](045-durable-worker-exclusions.md) | historical TypeScript implementation; not part of the Rust engine |
| [046 — Self-lifting merge holds](retired/046-self-lifting-merge-holds.md) | retired 2026-12-10 (red-pen); never built in Rust. Holds follow Spec 070 ruling 54 |
| [050 — Owner task controls](050-owner-task-controls.md) | implemented (TypeScript command history). Spec 070 owns current commands. |
| [051 — Interactive tasks](051-interactive-tasks.md) | retired at the Rust cutover by Spec 070 ruling 28; TypeScript implementation is history |
| [052 — Usage level](052-usage-level.md) | implemented |
| [053 — Demand-based profile selection](053-demand-based-selection.md) | implemented |
| [054 — Required proof when a repository overrides validation policy](retired/054-required-proof-admission.md) | retired 2026-12-11 (Spec 070 ruling 28); current evidence and acceptance live in the orchestration contract (Merge and closeout) |
| [055 — Source-immutable author-side proof execution](retired/055-source-immutable-proof-executor.md) | retired 2026-12-11; author-side proof execution retired at the Rust cutover by Spec 070 ruling 28; current evidence and acceptance live in the orchestration contract (Merge and closeout) |
| [056 — Repository namespace re-key](retired/056-repository-namespace-rekey.md) | retired 2026-12-11; repository re-key retired at the Rust cutover by Spec 070 ruling 28; TypeScript implementation is history |
| [057 — Retained change review and source approval awaiting proof](retired/057-retained-change-review.md) | retired 2026-12-11; retained review lives in Spec 058 and vision; the awaiting-proof protocol retired with Spec 070 ruling 28 |
| [058 — Responsible tasks](058-responsible-tasks.md) | approved (listed slices and rollout steps installed); TypeScript lifecycle history. Spec 070 owns current planner and recovery behavior. |
| [059 — Subscription usage pressure gauge](retired/059-usage-gauge.md) | retired 2026-11-17 (task 1302); subscription usage belongs to host apps and their plugins |
| [060 — Named project agents](060-named-project-agents.md) | implemented (TypeScript); the stored agents list is retired from the project record (nucleus#2034). Rust verifies responsible planners under Spec 070 rulings 8 and 23. |
| [061 — Author proof files reach the retained reviewer](retired/061-worker-proof-files.md) | retired 2026-12-11; author proof files retired at the Rust cutover by Spec 070 ruling 28; retained review lives in Spec 058 |
| [062 — BB host adapter](retired/062-bb-host-adapter.md) | retired 2026-12-11; historical BB adapter; BB retired as a Nucleus host by Spec 070 ruling 5; T3 is the current operating host (vision) |
| [065 — A host-agnostic ACP task session](065-acp-task-session.md) | historical TypeScript implementation; the Rust engine retains the ACP session design. Spec 070 owns Rust lifecycle behavior. |
| [066 — One reconciler](retired/066-one-reconciler.md) | retired 2026-12-10 (red-pen); Spec 070 replaced it (the model, decision table and observations) |
| [067 — Explicit resolution](retired/067-explicit-resolution.md) | retired 2026-12-10 (red-pen); TypeScript controls. Rust task commands are Spec 070 Commands; source acceptance is the orchestration contract |
| [068 — Self-healing](retired/068-self-healing.md) | retired 2026-12-10 (red-pen); Spec 070 Faults owns recovery |
| [069 — A scheduler that scales with active work](retired/069-scheduler.md) | retired 2026-12-10 (red-pen); its restart rule lives in Spec 070 ruling 30 |
| [070 — A small task engine, in Rust](070-small-engine.md) | approved; current engine and cutover rulings |
| [071 — Detail views for tasks, leads and papercuts](071-detail-views.md) | approved; briefed |
| [072 — External MCP server for planning and task control](072-mcp-server.md) | approved; design reference |
| [073 — Big batch tasks with sharded paged waves and opt-in wave review](073-batch-tasks.md) | implemented; current owner of batch behaviour |
| [074 — Autonomous lane sequences and checkpoints](retired/074-lane-sequencing.md) | retired after Spec 076 was implemented (2026-12-07); historical design and migration record |
| [075 — Milestone scope, QA and release approval](075-milestones.md) | active (approved 2026-12-04); simplification ruled 2026-12-10 (decision 7) |
| [076 — Lane runways](076-lane-runways.md) | implemented; replaces Spec 074 |

## Host adapters

The [ACP task session](065-acp-task-session.md) is the host-agnostic provider: an
ACP agent whose session is one Nucleus task's thread, with no model. A host
adapter holds its turn while its role threads are active and releases it
between them.

T3 is the current native host. The [architecture](../architecture.md#modules)
points to its Rust adapter. The [earlier T3 adapter](retired/t3code-host-adapter.md) and
[BB adapter](retired/062-bb-host-adapter.md) retain the TypeScript implementation record.

## Retired specs

| Spec | Status |
| --- | --- |
| [031 — Machine-wide heavy-validation budget: Queue's side (retired)](retired/031-heavy-validation-budget.md) | retired 2026-10-02; replaced by 035 at migration step (c) |
| [023 — Brief drafts](retired/023-brief-drafts.md) | retired 2026-09-27; folded into leads (Spec 026) |
| [042 — Project owner threads and dormant projects](retired/042-project-owners.md) | retired 2026-11-02 (Spec 058 cutover 5); owner records stay readable, notices follow the planner |
| [043 — Declared review stages](retired/043-declared-review-stages.md) | retired 2026-10-06; kept as the historical evidence contract |
| [014 — Inspected stopped-revision head recovery](retired/014-inspected-stopped-revision-head-recovery.md) | retired 2026-10-14; the owner verbs settle stopped revisions |
| [039 — Operator re-review after an insufficient approval](retired/039-operator-rereview.md) | retired 2026-10-15; `move to=review` supersedes re-review, and external owner revisions retired 2026-11-02 |
| [044 — Saved reviewer progress](retired/044-reviewer-checkpoint-continuation.md) | retired 2026-10-14; checkpoints stay saved evidence, continuation is the owner verbs |
| [047 — Merged-task retention reconciliation at the integration base](retired/047-merged-task-retention-reconciliation.md) | retired 2026-10-14; covered by `retry_effect` |
| [048 — Owner completion of an accepted report without a PR](retired/048-owner-report-completion.md) | retired 2026-10-14; replaced by the Spec 050 `complete` verb |
| [049 — Evidence-based reconcile-and-continue recovery](retired/049-reconcile-and-continue.md) | retired 2026-10-14; the one reconciler and the owner verbs replaced it |
| [029 — Portable records](retired/029-portable-records.md) | retired 2026-10-31 (R3); export/import removed, old exports stay inert history |
| [034 — Shadow-run stream producer](retired/034-shadow-run-stream.md) | retired 2026-10-31 (R3); producer removed, written files and rows stay inert history |
| [063 — Proof execution through host runs](retired/063-proof-execution-host-runs.md) | retired 2026-11-17 (decision 1b60743c); Nucleus run mechanics have no effect on consumer proof |
| [064 — Proof execution under cooperative qualification](retired/064-proof-execution-cooperative-route.md) | retired 2026-11-17 (decision 1b60743c); Nucleus run mechanics have no effect on consumer proof |
