# 053 — Demand-based profile selection

Status: implemented
Owner: Nucleus runtime and UI maintainers
Created: 2026-10-21
Decision owner: operator (Tom, 2026-10-21: "remove the 'worker, reviewer,
coordinator' role switches and lean more into capability and cost metrics …
base the choice off the complexity of the task, the position of the slider and
the relative cost of the options"; "Continue with the demand formula")
Governing refs: [Spec 030](retired/030-routing-changes.md) (routing, capability fit),
[Spec 052](052-usage-level.md) (usage level, brackets, explicit requests),
[Spec 070](070-small-engine.md) rulings 1, 5, 51 and 64,
[orchestration contract](../contracts/orchestration.md) (profile eligibility)

This text describes the current Rust engine. T3 is the only host
([Spec 070 ruling 5](070-small-engine.md#rulings)), and the engine selects
profiles for worker and reviewer runs only. The rulings and dates below are
kept; the cross-host selection, coordinator demand and board preview they
first appeared with are retired.

## Problem

Before demand-based selection, role and scope switches filtered the pool.
The operator used them to keep strong models off trivial work. A soft
capability preference then weighted the remaining profiles. Task complexity
and the usage slider had little influence, and supervisors pinned profiles
to get the strength they wanted.

## Rule

Each run gets a **demand**: the capability bracket it needs
([Spec 052](052-usage-level.md)).

```
worker      = the usage level's start bracket for the task's complexity,
              adjusted by the step-up after an applied changes-required
              review and by an amended-complexity reselection
reviewer    = never above the worker's actual profile: one bracket below at
              Low and Normal; at High one below a Heavyweight or Frontier
              worker and on a Worker worker's bracket; the worker's bracket
              at Extra high and Maximum; Mechanical for a Mechanical worker
              (Spec 052, 2026-11-23); on the worker's bracket for a critical
              task
```

- **Task complexity** is the task's `complexity` (`very_low`..`very_high`).
  Admission requires it (Tom, 2026-10-21, delivered 2026-10-22: a new
  submission without `complexity` is refused, naming the field, at every
  intake that creates a task); a stored task without one counts as `medium`.
- **Profile capability** is four brackets (Tom, 2026-11-19): Mechanical,
  Worker (what were medium and high, one pool), Heavyweight and Frontier. An
  unrated profile counts as Worker.
- **Start bracket:** the usage level sets where a worker starts
  ([Spec 052](052-usage-level.md)). At Normal very-low and low complexity start
  on Mechanical, medium and high on Worker, very high on Heavyweight. Low starts
  one bracket below the bracket the task may climb to, High and Extra high at
  it (up to Heavyweight), Maximum one bracket above the task's own (Worker,
  Heavyweight or Frontier, Tom 2026-11-23).
- **No role offsets** (Tom, 2026-11-19). The worker's bracket comes only from
  complexity, the usage level and the step-up. The coordinator role is
  retired ([Spec 070 ruling 1](070-small-engine.md#rulings)): code handles
  mechanical faults, so there is no coordinator demand and no
  `queue.demand-offsets` setting.
- **Step-up after review changes** (Tom, 2026-11-17): an applied
  `changes_required` review authorizes one climb for the next worker run, one
  bracket from the bracket the worker actually ran on and capped by the
  request-only rules in Spec 052. The climb is recorded once per review run;
  the revision continues on a fresh agent at the climbed profile. Apart from
  this one step-up, review history never adds demand: a stronger worker model
  is selected only by an explicit profile request or ordinary provider-failure
  handling. An honoured profile request still replaces automatic selection.

## Selection

Selection runs in the Rust engine's profile gate at launch. Every caller —
first dispatch, revision, failover and brief-requested launches — reads the
same demand and rotation counts.

1. **Candidates.** Enabled stored profiles that T3's catalog can launch:
   provider, model, mode and feature values offered, and the profile's effort
   among the model's offered efforts (Spec 052). A required profile the
   catalog cannot launch holds the run with that reason; there is no other
   host to try, because T3 is the only host.
2. **Permission.** Automatic selection excludes request-only brackets at the
   current usage level (Spec 052). An explicit request with a reason may
   reach them; a reviewer request never exceeds the worker's bracket.
3. **Bracket fit.** The set starts with profiles at or below the demand's
   ceiling. Among them, a bracket that meets the demand beats a shortfall,
   then the closest bracket to the demand wins; a shortfall takes the most
   capable eligible bracket at or below the ceiling. A profile above the
   ceiling is never automatic for a worker except at Maximum, whose ceiling
   is Frontier, and by the paused-bracket step-up
   ([Spec 070 ruling 51](070-small-engine.md#rulings)). A reviewer takes the
   nearest permitted bracket at or above its demand, or the most capable
   permitted profile, rather than wait. A retained binding that still meets
   its floor continues on its thread; lowering complexity alone keeps an
   eligible retained worker.
4. **Review independence.** For a reviewer, profiles sharing a model with any
   author — the current worker, earlier workers, or a review-entry task's
   declared author — are set aside when a usable different model exists. A
   shared model never blocks the task: the launch proceeds with a usable
   profile and records the overlap ([Spec 070 ruling 64](070-small-engine.md#rulings),
   Tom, 2026-11-27).
5. **Rotation by weight share.** Each kept profile carries its **weight**
   stop's share (below). Selection reads the role's own assignment history:
   the profile's charges in the role's most recent 50 assignments, then its
   group's recent charges across roles, then lifetime charges in the role,
   then the group's lifetime charges, then the profile id. The lowest recent
   use over share goes first, so a reviewer run never counts against a worker
   turn or the reverse (Tom, 2026-11-22, nucleus#1558). When rotation counts
   are unreadable or all zero, a uniform sample picks among the best-tier
   profiles weighted by share.
6. **Shortfall.** If no profile can launch for the role, the run waits: the
   task's wait names the level, the demand bracket and the cause (Spec 052,
   Diagnostics). Nothing is charged and no thread is created.

## Weight is a five-stop rotation slider; Cost is retired (Tom, 2026-11-21)

Profile **Cost** ratings are removed. The integer **Weight** is a five-stop
slider beside Capability: `fewest`, `fewer`, `default`, `more`, `most`,
Default at the centre and for every new profile. Each stop sets its relative
share of Default — 50%, 75%, 100%, 150% and 200% (Tom, 2026-11-22, replacing
the 2026-11-21 stops of 80% to 120%). A share orders rotation among profiles
already eligible for the run. It is never an admission criterion and never a
promised percentage of all work. Equal weights get equal rotation opportunity
whatever a profile's former cost. This supersedes the 2026-11-04 ruling that
cost leans rotation without excluding; that rule is history.

## Explicit requests

A brief's `profileRequests` (or a batch sweep's worker override) names a
profile, a reason and an effort override for one role
([Spec 052](052-usage-level.md)). A required request that is missing,
disabled, paused, or cannot launch in T3 holds the run with the reason
named. Reviewer independence still prefers a different model, but a required
request launches as asked and records the overlap.

## What retires

The pool's `roles` and `scopes` switches and the soft capability-fit
multiplier (demand replaces it); a task's `scope` stays readable history and
no longer gates selection. The `byRequest` flag was retired on 2026-11-09
(Spec 052). Retired with the TypeScript engine: the coordinator role and its
Mechanical demand, cross-host worker selection and host-kind waiting,
per-host vocabulary tables, the board's pre-switchover demand preview
(Tom approved that preview on 2026-10-21; the switch deleted the old weighted
path and the preview with it), cost-based filters, and role-demand offsets.
The current settings format carries only canonical profile fields; retired
TypeScript fields are never written back.

## Decisions kept as history (Tom, 2026-10-21)

1. **Ratings fill the high gap.** Deepseek v4 Flash was rated `high`
   capability at `medium` cost, so a high-demand worker at Normal picked it
   over Sol. Cost ratings are gone (2026-11-21); the capability brackets
   remain, now four (2026-11-19).
2. **Reviewer offset 0.** "Match the task" — superseded 2026-11-19: the usage
   level sets the reviewer's bracket (Spec 052).
3. **Sol unflagged, Opus flagged at switchover.** Superseded 2026-11-09: the
   `byRequest` flag is retired and Frontier is request-only by bracket.
4. **Complexity required after the preview** (delivered 2026-10-22). A new
   task without `complexity` is refused at admission; stored tasks without
   one count as `medium`.
5. **Escalation keeps its reservation** (Tom, 2026-10-22). Retained as
   history: the current engine reserves no strictly-higher profile for
   escalation. Review independence prefers a different model, and the
   step-up above is the only automatic climb.
6. **Role offsets in Settings** (Tom, 2026-10-22, built in #592). Retired
   2026-11-19 with the brackets: no role has an offset.

## Acceptance

| # | Case | Expected |
| --- | --- | --- |
| 1 | Complexity medium, Normal, worker | Every Worker profile rotates by weight share, none is starved; a review asking for changes never climbs past Worker |
| 2 | Complexity high, Normal, worker | Starts on Worker; after an applied changes-required review, climbs once to Heavyweight |
| 2b | Same task, reviewer, Worker author | Mechanical (one bracket below) at Low and Normal; on the author's bracket at High, Extra high and Maximum |
| 3 | Complexity very_high, Normal | Starts on Heavyweight. Frontier requires an explicit request. |
| 4 | Same task at Maximum | Starts on Frontier; a medium task starts on Heavyweight and a low one on Worker |
| 5 | Same task at Low after an approved submission | Starts one bracket below the bracket it may climb to |
| 6 | Reviewer shares an author model | Prefer a usable different model. Use the best usable fallback or an honoured required request and record the overlap ([Spec 070 ruling 64](070-small-engine.md#rulings)). |
| 7 | Signed-off request (explicit request with a reason) | Used for that role whatever the demand; if it cannot launch in T3, the run waits with the reason named and no fallback |
| 8 | Settings saved from the retired TypeScript format | The current format carries only canonical fields; saves never write retired membership or cost fields back |
| 9 | Two profiles at the same capability, weights More and Default | Share follows the stops (150:100); Most and Fewest give 200:50, so 160:40 over 200 picks |
| 10 | Same capability, equal weight | Equal rotation opportunity; weight orders rotation and never gates eligibility |
| 11 | Unavailable subscription group in the set | Skipped; the rest of the set rotates. When every profile at or below the ceiling is paused, selection steps up one bracket (Spec 052) |
| 12 | Profile T3's catalog no longer offers (model, mode, feature value or effort) | Unavailable with the reason named; never selected for launch, and a required request waits |
| 13 | No eligible profile for a role | The run waits naming the level, demand bracket and cause; no charge, no thread, and an earliest-expiring group pause is named when one blocks |
| 14 | Most-weighted profile with many reviewer runs, against a Fewer worker-only profile with a recent worker turn | Most is picked: reviewer runs never count against its worker rotation |
| 15 | Most against Fewer over 60 worker picks | Converges near 200:75, about 44 and 16 |
| 16 | Task without stored complexity (pre-requirement history) | Counts as medium demand; new submissions without complexity are refused at admission |

