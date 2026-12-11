# 052 — Usage level

This is a dispatch policy setting, not subscription usage monitoring. Provider
subscription displays belong to host apps and their plugins (Spec 059 is
retired).

Status: implemented
Owner: Nucleus runtime maintainers
Created: 2026-10-18
Decision owner: operator (Tom, 2026-10-18: "slide the slider all the way to the
right and the Queue will pick those models by default without having to ask for
it")
Governing refs: [Spec 030](retired/030-routing-changes.md) (routing, cost and capability),
[Spec 053](053-demand-based-selection.md) (demand and rotation),
[Spec 070](070-small-engine.md) rulings 5, 8, 28 and 51,
[orchestration contract](../contracts/orchestration.md) (dispatch)

This text describes the current Rust engine. T3 is the only host
([Spec 070 ruling 5](070-small-engine.md#rulings)); the TypeScript engine's
per-host vocabulary tables and cross-host selection are retired. The rulings
and dates below are kept; the machinery they first described is gone.

## Problem

Frontier profiles are by request at Low, Normal and High: automatic selection
never lands on one there. When the operator has plenty of usage, asking per
task is friction. When usage is tight, nothing holds automatic selection to
cheap profiles.

## Profiles are Nucleus's own

- **The profile list is Nucleus's own** (Tom, 2026-11-06: "have the host app
  provide a list of all the providers and models, then allow the operator to
  create profiles based on their selections"; 2026-11-07: the list set up in
  Nucleus is the one that is kept). Nucleus stores its own profile records —
  id, name, provider, model, capability bracket, weight, effort, enabled flag,
  subscription group, provider instance, runtime mode, feature values and
  notes — in the engine's Profiles settings domain. Only an authenticated
  operator session edits them ([Spec 070 ruling 8](070-small-engine.md#rulings)).
- **T3 reports what it can run.** The engine holds T3's provider catalog: every
  provider instance, its models, the thinking (effort) options, runtime modes
  and feature values each model offers. A stored profile is a launch candidate
  only when this catalog offers its provider and model, its mode and feature
  values, and its effort level. Otherwise the profile is unavailable, with the
  reason named at selection and in Settings. There is no silent fallback to a
  different model, mode or effort. When T3 is unavailable, the editor keeps the
  last usable choices and refresh can reload the cache.
- **One effort, one mode** (nucleus#1365, Tom 2026-11-19: "There should only
  ever be one field for this setting in the profile settings UI"). A profile
  stores one effort on one canonical scale (`off`, `minimal`, `low`, `medium`,
  `high`, `xhigh`, `max`, `ultra`) and one runtime mode. At launch the T3
  adapter resolves the effort to the option this model offers; a model that
  does not offer the stored effort makes the profile unavailable.
- **Providers are canonical.** The engine's provider vocabulary is `codex`,
  `claude`, `pi`, `grok`, `cursor`, `opencode`, `copilot`, `omp`,
  `antigravity`, `muse`, `fx` and `kiro`, with the provider's own model ids.
  T3 is the only host, so there is no per-host spelling table to keep in sync.
- **Subscription group.** A profile's group is its explicit group when set,
  else the provider instance that can launch it. A manual pause in Profiles or
  a provider-limit pause until its reset makes the group unavailable. Paused
  groups leave automatic selection; a required profile in one waits with the
  reset time named (see the step-up rule below).

## The usage level

The operator sets one host-wide usage level on a five-stop slider (Settings →
Dispatch limits): **low, normal, high, extra high and maximum**
(Tom, 2026-11-17; `minimal` is removed). Normal is the default. A level above
Normal may carry an end time, picked in local time, when it returns to Normal;
moving to a lower level clears it (Tom, 2026-11-09). Expiry is read from the
stored setting at dispatch, so no screen can keep showing a stale level.
Settings edits autosave ([Spec 070 ruling 8](070-small-engine.md#rulings)); an
invalid value is not sent.

## Capability brackets

Profile capability is four brackets (Tom, 2026-11-19: "a simpler 4 point
bracketing system … essentially we're just combining medium and high to create
a pool of workers"). Task complexity keeps its own five-point scale.

| Bracket | Was |
| --- | --- |
| **Mechanical** | `low` |
| **Worker** | `medium` and `high`, one pool |
| **Heavyweight** | `very_high` ("extra high") |
| **Frontier** | `frontier` |

An unrated profile counts as Worker. "The top two" are Heavyweight and
Frontier. Frontier is a capability bracket, not a cost (Tom, 2026-11-09); the
2026-10-01/15 rule that very_high cost meant frontier is retired.

A task's **own bracket**: very-low and low complexity are Mechanical, medium
and high are Worker, very high is Heavyweight. The bracket it **may climb to**
is its own, one higher for high and very high: the medium/high difference is
the step-up (Tom, 2026-11-19: "a medium complexity task goes to a Worker
profile, a high complexity task starts on a Worker but can escalate to a
Heavyweight if it needs to").

## Where a worker starts

| Complexity | Low | Normal | High | Extra high | Maximum |
| --- | --- | --- | --- | --- | --- |
| very low, low | Mechanical | Mechanical | Mechanical | Mechanical | Worker |
| medium | Mechanical | Worker | Worker | Worker | Heavyweight |
| high | Worker | Worker | Heavyweight | Heavyweight | Heavyweight |
| very high | Heavyweight | Heavyweight | Heavyweight | Heavyweight | Frontier |

At Low the worker starts one bracket below the one it may climb to. At Normal
it starts on its own bracket. At High and Extra high it starts at the bracket
it may climb to, capped at Heavyweight. Maximum is smoothed (Tom, 2026-11-23):
it starts each task one bracket above its own, ceilings at Frontier, and no
longer runs every worker on Heavyweight or Frontier.

| Worker on | Low, Normal | High | Extra high, Maximum |
| --- | --- | --- | --- |
| Frontier | Heavyweight | Heavyweight | Frontier |
| Heavyweight | Worker | Worker | Heavyweight |
| Worker | Mechanical | Worker | Worker |
| Mechanical | Mechanical | Mechanical | Mechanical |

The reviewer table above is the reviewer's bracket by worker bracket and
level (Tom, 2026-11-19 and 2026-11-23): one bracket below the worker at Low
and Normal; at High one below a Heavyweight or Frontier worker and on a Worker
worker's bracket; on the worker's bracket at Extra high and Maximum. A
Mechanical worker always gets a Mechanical reviewer, and no reviewer runs
above its worker. A critical task's reviewer runs on the worker's bracket;
when no usable profile carries it, the nearest permitted bracket above serves,
and otherwise the most capable permitted profile. A fresh automatic reviewer
below the worker's bracket on a critical task records both profiles and the
reason.

## Request-only brackets and explicit requests

At Low, Normal and High, Frontier is request-only. At Low and Normal,
Heavyweight is also request-only unless the task may climb to it (very-high
complexity) or has earned it by a step-up. At Extra high and Maximum nothing
is request-only. Automatic selection excludes request-only profiles; an
explicit request with a reason reaches them, subject to availability, effort
support and the role rules ([Spec 053](053-demand-based-selection.md)).

**Explicit profile requests (Tom, 2026-11-22).** A planner can request a
profile for a role with a reason in the brief, through `profileRequests`; a
batch exception sweep can carry one worker override. The request applies on
that role's next run, and the launch records the reason. There is no
board sign-off step and nothing waits for profile approval (Tom, 2026-11-22).
A required request that cannot launch — missing, disabled, paused, or with no
matching model, mode or effort in T3 — holds the run with that reason named;
it never falls back silently. A reviewer request above the worker's bracket
is refused. Workers and reviewers cannot request a profile for themselves.
The retired `byRequest` pool flag (Tom, 2026-11-09), role-demand offsets
(Tom, 2026-11-19) and the `minimal` level stay retired.

## Step-up, amended complexity and paused brackets

- **Step-up after changes-required.** When an applied review requests changes
  on a task that started below the bracket it may climb to, the next worker run
  climbs one bracket, never past it: a medium task stays on Worker, a high
  task climbs once to Heavyweight, and very-low and low tasks stay on
  Mechanical. A very-high task steps up to at most Heavyweight at Low, Normal
  and High, and to Frontier at Extra high. At Maximum a high task starts on
  Heavyweight and may climb once to Frontier; a very-high task already starts
  on Frontier. Only the applied review outcome authorizes the climb — never
  the `changes_requested` phase alone — and one climb is recorded per review
  run, so a retained thread cannot climb twice on one review. The revision
  launches on a fresh agent at the climbed profile; later same-bracket
  revisions continue that binding.
- **Amended complexity.** Raising complexity reselects a retained role that
  sits below its new start bracket at the current usage level on its next
  fresh reservation; the new thread receives the existing brief and review
  context, and `nucleus next` explains the pending reselection. A required
  profile request takes precedence. Lowering complexity alone keeps an
  eligible retained role and its thread.
- **A fully paused bracket steps up** ([Spec 070 ruling 51](070-small-engine.md#rulings)).
  When subscription pauses block every otherwise eligible profile within the
  ordinary ceiling, automatic selection tries the nearest available bracket
  above it. Heavyweight and Frontier still follow the request-only rules
  above, so the step-up never reaches a request-only bracket. The launch
  records the bracket it stepped up from. A required profile waits for its
  group instead.
- **Roles.** The engine selects profiles for worker and reviewer runs only.
  The recovery coordinator role is retired ([Spec 070 ruling 1](070-small-engine.md#rulings));
  code handles mechanical faults, and there is no coordinator demand. Review
  independence is a preference: the reviewer avoids every author model when a
  usable profile allows it, and a shared model never blocks the task
  ([Spec 070 ruling 64](070-small-engine.md#rulings), Tom, 2026-11-27).

## The Low submission gate

Submitting a high or very-high complexity task while Low is in force opens
one operator decision linked to the task and holds its dispatch
(Tom, 2026-11-17). The gate is decided at admission, with the level then in
force: work submitted earlier, or already running when the level changes, is
never held by it. The operator answers on the board, in the task planner's
thread card, or by a relayed chat answer naming the decision's option
exactly ([Spec 070 ruling 67](070-small-engine.md#rulings)). A decline keeps
the hold. Raising the level or lowering the complexity withdraws the
question and clears the gate's hold.

## Diagnostics and Settings

- When usage bounds leave a role without an automatic profile, the task wait
  names the level, the demand bracket and the cause — missing, disabled,
  paused (with its reset), no matching model or effort in T3, or outside the
  eligible pool — and `nucleus next` shows the same detail. Nothing parks
  silently behind a profile problem.
- Settings → Profiles edits the stored records: a new profile picks a
  provider and model from the T3 catalog, then capability, weight, effort,
  mode and that model's feature values, plus a name and notes. A row shows a
  status only for a problem (unavailable in T3, or a paused group), and a
  usage strip filled relative to the busiest profile in the rendered list
  (nucleus#1501, nucleus#1502, Tom, 2026-11-19). The strip's selector picks
  All, Workers or Reviewers; each view reads that view's own most recent 50
  recorded assignments, so heavy worker traffic cannot evict reviewer
  samples. Selection rotation is unchanged by the view.

## Retired with the TypeScript engine

The Paseo and BB hosts and their fields ([Spec 070 ruling 5](070-small-engine.md#rulings)),
per-host vocabulary tables and provider spellings, the one-time Paseo
`config.agentProfiles` import, cross-host catalog checks, pool `roles` and
`scopes` switches (Spec 053), the `byRequest` flag, role-demand offsets, the
coordinator role, the board's demand preview and effective-policy reads, and
the `minimal` usage level. Stored histories keep their recorded profiles and
reasons; none of the retired machinery gates a launch in the current engine.

