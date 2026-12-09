# Spec 073 — Big batch tasks with sharded paged waves and opt-in wave review

Status: approved (core shape settled by Tom, 2026-12-04).
Audience: engine implementers, reviewers and planners

[Spec 070](070-small-engine.md) governs the Rust engine's lifecycle, pure
decision boundary and hard gates. This specification defines durable batch
tasks built on top of those invariants.

## Problem and goals

High-volume repetitive corpus work—such as sweeping hundreds or thousands of
files across one repository—fails at both extremes of single-item task
orchestration:

- **One task per item** creates hundreds of worktrees, branches, PRs and
  review/merge cycles, saturating Forge rate limits and planner attention.
- **One ad-hoc multi-item prompt** hits T3's assignment size limit, exhausts
  worker context windows and loses progress on crash or timeout because
  per-item state is not durable.

A batch task resolves both by admitting **one durable manifest task** that the
engine partitions into `S` parallel shards (at most one PR per shard), executed
in bounded paged waves materialised into run scratch, with automatic thread
rotation on the same shard worktree, opt-in per-wave independent review and an
end-of-shard exception sweep.

Goals:

- **Unbounded corpus, bounded concurrency:** Accept manifests of arbitrary item
  counts while occupying at most `S` active dispatch slots (one per active
  shard) and `S` shard worktrees.
- **Constant-size prompts:** Never embed the manifest or full wave payloads in
  role assignments; pass each wave's bounded slice through a read-only JSON file
  in run scratch.
- **Durable per-item recovery:** Commit item states (`pending`, `leased`, `done`,
  `approved`, `failed`, `skipped`) with wave numbers and commit SHAs in SQLite
  so crashes, restarts and thread rotations never redo committed work.
- **Preserved Spec 070 invariants:** Keep pure per-shard lifecycle decisions,
  run-scoped authenticated callbacks, [hard gates](070-small-engine.md#hard-gates)
  (exact-head approval and dirty-worktree custody) and no Nucleus-held merge
  turn ([Spec 070 ruling 13](070-small-engine.md#rulings)).

Non-goals: cross-repository sharding within one task, mid-flight re-sharding or
manifest amendment after admission.

## Manifest and admission model

### Brief frontmatter (`queue.batch`)

`BriefPolicy` extends `queue` with an optional `batch` object:

```yaml
---
queue:
  complexity: low
  weight: normal
  batch:
    shards: 4
    waveSize: 10
    rotateEveryWaves: 5
    reviewMode: final
    exceptionSweep:
      enabled: true
      complexity: medium
      profileRequest:
        profileId: claude-sonnet
        reason: Resolve edge-case failures with a stronger model
---
```

| Field | Type & bounds | Default | Meaning |
| --- | --- | --- | --- |
| `shards` | integer `1..=32` | `1` | Maximum parallel shards (`S`). Clamped at admission to distinct deterministic shard groups so no empty shard is created. |
| `waveSize` | integer `1..=250` | `10` | Maximum items leased per wave (`W`). |
| `rotateEveryWaves` | optional integer `>= 1` | omitted | Rotate worker (and wave-reviewer) child threads after every `K` completed waves. When omitted, threads rotate only on context pressure, profile change or thread loss. |
| `reviewMode` | `final \| wave` | `final` | `final` reviews once on the shard PR; `wave` reviews every wave diff locally before advancing. |
| `exceptionSweep.enabled` | boolean | `true` | Run an end-of-shard sweep wave over remaining `failed` items. |
| `exceptionSweep.complexity` | optional `Complexity` | task `queue.complexity` | Complexity bracket used during the exception sweep. |
| `exceptionSweep.profileRequest` | optional `ProfileRequest` | omitted | Optional worker profile request for the exception sweep, validated under [Spec 052](052-usage-level.md) and [Spec 070 ruling 9](070-small-engine.md#rulings). |

Admission rules:

- `queue.batch` requires a manifest at admission and cannot combine with
  `queue.reportOnly: true` or `review_entry` (`--review`).
- Supplying a manifest without `queue.batch` uses the defaults above and still
  requires `queue.complexity`.
- `amend` rejects any change to `queue.batch`; changing batch parameters or
  corpus items requires cancelling and resubmitting.
- Any unknown key under `queue.batch` fails admission by name.

### Manifest item schema

A manifest is a JSON object:

```json
{
  "version": 1,
  "items": [
    {
      "id": "docs/api/auth.md",
      "shardKey": "docs/api",
      "payload": {
        "path": "docs/api/auth.md",
        "operation": "update-links"
      }
    }
  ]
}
```

- `version`: required integer `1`. Unsupported versions fail admission.
- `items`: non-empty array of item objects:
  - `id` (string, required): 1–256 UTF-8 bytes, non-blank, no NUL or control
    characters, unique within the manifest.
  - `payload` (JSON value, required): item inputs serialized verbatim into the
    wave scratch file, bounded to 64 KiB serialized JSON per item.
  - `shardKey` (string, optional): grouping key ensuring items that touch shared
    files or subsystems land on the same shard branch without cross-PR merge
    conflicts.

### Deterministic shard partitioning

At admission, items are grouped by `group_key = item.shardKey.unwrap_or(item.id)`.
Groups are sorted deterministically by `(item_count DESC, sha256(group_key) ASC)`
and assigned greedily to the shard in `0..S` with the fewest assigned items
(breaking ties by lowest `shard_index`). Empty trailing buckets are omitted so
`effective_shards <= min(S, group_count)`. Within each shard, items keep their
original manifest order (`ordinal`).

### Admission via CLI and MCP

- **CLI (`nucleus task.add`):** Accepts `--manifest <FILE>`. Reads the brief
  from stdin and the manifest JSON from `<FILE>`, and sends both in the
  planning/task admission payload (`POST /v1/planning/{project}/tasks`). Refuses
  `--manifest` together with `--review` or `--planning-commit`.
- **MCP (`task_add`):** Extends the [Spec 072](072-mcp-server.md) `task_add`
  tool arguments with an optional `manifest` object matching the schema above,
  applying the exact same validation, actor attribution (`mcp-client:<id>:<name>`) and
  atomic persistence.

The engine validates the brief, manifest and repository route before inserting
`tasks`, `batch_configs`, `batch_shards` and `batch_items` in one SQLite
transaction. Because the manifest lives in `batch_items` rather than
`tasks.brief`, the brief stays small and readable. Final-review batches
dispatch by shard. Per-wave review batches remain queued until Cut 3.

## Durable store model

Batch state adds three `STRICT` SQLite tables referencing `tasks(id)`:

### `batch_configs`

```sql
CREATE TABLE batch_configs (
  task_id TEXT PRIMARY KEY REFERENCES tasks(id),
  shard_count INTEGER NOT NULL CHECK (shard_count > 0),
  wave_size INTEGER NOT NULL CHECK (wave_size > 0),
  rotate_every_waves INTEGER CHECK (rotate_every_waves IS NULL OR rotate_every_waves > 0),
  review_mode TEXT NOT NULL CHECK (review_mode IN ('final', 'wave')),
  exception_sweep TEXT NOT NULL CHECK (json_valid(exception_sweep)),
  manifest_digest BLOB NOT NULL CHECK (length(manifest_digest) = 32),
  total_items INTEGER NOT NULL CHECK (total_items > 0)
) STRICT;
```

### `batch_shards`

```sql
CREATE TABLE batch_shards (
  task_id TEXT NOT NULL REFERENCES tasks(id),
  shard_index INTEGER NOT NULL CHECK (shard_index >= 0),
  phase TEXT NOT NULL CHECK (phase IN (
    'queued', 'working', 'wave_reviewing', 'wave_changes',
    'pr_publishing', 'pr_reviewing', 'merging', 'closing',
    'done', 'cancelled', 'blocked', 'error'
  )),
  worktree_path TEXT,
  branch TEXT NOT NULL,
  base_head TEXT,
  head TEXT,
  reviewed_head TEXT,
  reviewed_wave INTEGER NOT NULL DEFAULT 0 CHECK (reviewed_wave >= 0),
  current_wave INTEGER NOT NULL DEFAULT 0 CHECK (current_wave >= 0),
  waves_since_rotation INTEGER NOT NULL DEFAULT 0 CHECK (waves_since_rotation >= 0),
  sweep_started INTEGER NOT NULL DEFAULT 0 CHECK (sweep_started IN (0, 1)),
  threads TEXT NOT NULL CHECK (json_valid(threads)),
  run TEXT CHECK (json_valid(run)),
  pr TEXT CHECK (json_valid(pr)),
  verdict TEXT CHECK (json_valid(verdict)),
  attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 3),
  question TEXT CHECK (json_valid(question)),
  work_continuation TEXT CHECK (json_valid(work_continuation)),
  version INTEGER NOT NULL DEFAULT 1 CHECK (version > 0),
  PRIMARY KEY (task_id, shard_index)
) STRICT;
```

Key columns:

- `branch`: unique per-shard branch (`ns-{task_id}-s{shard_index}`).
- `worktree_path`: shard checkout under `<work-root>/<task_id>/s{shard_index}`.
- `base_head`: resolved `origin/<base>` commit recorded at shard branch start,
  forming the start of wave 1's diff range.
- `head`: latest verified local `HEAD` commit from the last completed wave (or
  published PR revision).
- `reviewed_head` and `reviewed_wave`: latest wave-approved or PR-approved
  exact commit SHA and wave number.
- `threads`: retained worker and reviewer child thread bindings for this shard.
- `run`: active run reservation (`role`, `instance`, `wave_number`,
  `credential_digest`, `scratch`, `revoked`, `report`).

### `batch_items`

```sql
CREATE TABLE batch_items (
  task_id TEXT NOT NULL,
  shard_index INTEGER NOT NULL,
  ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
  item_id TEXT NOT NULL,
  shard_key TEXT,
  payload TEXT NOT NULL CHECK (json_valid(payload)),
  state TEXT NOT NULL CHECK (state IN (
    'pending', 'leased', 'done', 'approved', 'failed', 'skipped'
  )),
  sweep_eligible INTEGER NOT NULL DEFAULT 0 CHECK (sweep_eligible IN (0, 1)),
  wave_number INTEGER CHECK (wave_number IS NULL OR wave_number > 0),
  commit_sha TEXT,
  note TEXT,
  attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
  updated_at_ms INTEGER NOT NULL,
  PRIMARY KEY (task_id, item_id),
  FOREIGN KEY (task_id, shard_index) REFERENCES batch_shards(task_id, shard_index)
) STRICT;

CREATE INDEX batch_items_shard_state
  ON batch_items (task_id, shard_index, state, ordinal);
```

For final review, each shard has an internal execution key for the standard
role, review, merge and cleanup machinery. It has no public task number.
The engine updates the shard, its execution state and the parent phase in the
same transaction. Each shard owns a per-shard T3 parent thread bound to its
shard worktree and branch, and delegates its role turns under that parent
without a `workspaceStrategy` override so T3 inherits the shard checkout.
When a terminal shard retains a sent run, Nucleus checks the role and its
parent against their launch-recorded bindings, or accepts the role as [a child
that never got a checkout](t3code-host-adapter.md#native-parenting). After the late-reply window,
it proves the parent gone before checking that the exact role is absent or
deleted. This order relies on [T3 serializing child creation and parent
deletion](t3code-host-adapter.md#native-parenting). For shards
without a run record, closeout accepts legacy stored role threads bound to the
shared batch-parent directory. A terminal thread binding mismatch parks under
`ParentBindingBlocked`.
A run that stays in T3 `preparing` past the startup bound surfaces as
`Stalled while preparing`, revokes and interrupts the run, and counts each
recovery against the per-cause 3-attempt bound in
[Spec 068](068-self-healing.md) before opening `Question::Retry`.

### Parent `tasks.phase` and attention aggregation

The parent `tasks` row keeps [Spec 070](070-small-engine.md#the-model)'s existing
`phase` enum, recomputed deterministically in the same transaction whenever any
shard transitions. Let `S` be the multiset of all `batch_shards.phase` values
for the task, and `N` be the non-terminal subset (`phase NOT IN ('done',
'cancelled')`):

1. **All shards terminal (`N` is empty):**
   - All shards `cancelled` -> `cancelled`.
   - Otherwise (at least one `done`) -> `done`.
2. **Non-terminal shards exist (`N` is non-empty):**
   - If every shard in `S` is `queued` -> `queued`.
   - Else if any shard in `N` is in `queued`, `working`, `wave_reviewing`,
     `wave_changes` or `pr_publishing` -> `working`.
   - Else every shard in `N` is in `{error, blocked, pr_reviewing, merging,
     closing}`; apply strict total precedence (earliest unresolved stage wins):
     1. Any `error` -> `error`
     2. Else any `blocked` -> `blocked`
     3. Else any `pr_reviewing` -> `reviewing`
     4. Else any `merging` -> `merging`
     5. Else (all `closing`) -> `closing`

**Attention and scheduling independence:**

- **Never hide unresolved shards:** Regardless of `tasks.phase` (for example,
  when one shard is `working` or `merging` while another is `blocked`, `error`
  or waiting on a question), the parent task's `TaskAttention` is **`Attention`**
  whenever *any* non-terminal shard has an open `question` (including
  `BatchExceptions`), `RunState::Input | Permission`,
  `ReviewPublicationBlocked`, `WorkspaceBlocked`, `ExternalMergeBlocked`,
  `HostObservationBlocked`, `Allowance`, or shard `phase IN ('blocked',
  'error')`.
- When no shard needs attention, `TaskAttention` is `Active` if any shard has
  a live `Starting`/`Running` turn, `Waiting` if any non-terminal shard remains,
  and `Finished` when `N` is empty.
- Per-shard scheduling reads each shard's own `batch_shards.phase` and `run`,
  so healthy shards continue executing while sibling shards wait on review,
  merge or planner input (subject only to task-level `hold`, `cancel` and
  `DispatchMode::Stopped`).

### Crash and restart reconciliation

1. Every state transition (`wave_complete`, `wave_review`, exception sweep, PR
   publication, merge) commits `batch_shards`, `batch_items` and `events` in a
   single SQLite transaction.
2. **Fence the old run before any reconciliation or re-lease:** A service
   restart or lost callback never assumes the previous worker run has stopped.
   Nucleus reconciles or re-leases an interrupted wave only after observing the
   exact `shard.run` quiescent (`RunState::quiescent()`) through the T3 host
   adapter—or after explicitly revoking the run (`run.revoked = true`), stopping
   it and confirming quiescence. Any late callback from a revoked credential is
   rejected. If the old run ended terminally on a still-alive thread without a
   report, Nucleus sends one report-reminder follow-up per
   [Spec 070 faults](070-small-engine.md#faults) before considering re-lease.
3. **Durable wave checkpoint attribution:** Workers record structured Git
   commit attribution on every wave commit via a commit trailer
   (`Nucleus-Wave-Checkpoint: {"task":"...","shard":0,"wave":3,"done":[...],"skipped":[...],"failed":[...]}`),
   and/or write `<scratch-root>/r/<12-hex>/wave-checkpoint.json` matching the
   committed `HEAD` before calling `nucleus report`.
4. **Attributing committed work without rerunning it:** Once the old run is
   fenced without a valid report, Nucleus inspects the shard worktree (`head`,
   `clean`/`dirty`):
   - **Attributed commit(s) in `shard.head..worktree_head`:** Nucleus parses
     valid `(task, shard, wave)` checkpoint trailers in `shard.head..worktree_head`
     (or verified `wave-checkpoint.json` matching `worktree_head`). Items
     attributed as `done`, `skipped` or `failed` in committed history are
     committed in SQLite at their exact `commit_sha` and `shard.head` advances to
     the latest attributed commit; those items are **never** re-leased or rerun.
     - If all leased items in wave `N` are attributed and the tree is clean,
       wave `N` settles directly into `wave_reviewing` (when `reviewMode: wave`
       and `shard.head != prev_reviewed_head`, keeping `current_wave = N` until
       approved) or the next wave (in `final` mode).
     - If only a subset of wave `N`'s leased items was committed with
       attribution (partial wave progress), Nucleus **preserves `shard.current_wave
       = N`** and keeps `shard.reviewed_head` unchanged (`H_{N-1}`). The remaining
       unattributed items stay `leased` in wave `N` (never returned to `pending`
       to be split into wave `N + 1`). The continuation launch resumes wave `N`
       with those remaining items so that wave `N` settles as one unit and, in
       `wave` mode, reviews the entire `prev_reviewed_head..shard.head` range
       covering both recovered and continuation commits.
   - **Unattributed commits or dirty worktree:** If `worktree_head != shard.head`
     contains commits without valid wave/item attribution, or if the worktree has
     uncommitted changes, Nucleus preserves the worktree per
     [Spec 070 hard gate #2](070-small-engine.md#hard-gates) and keeps `shard.current_wave
     = N` with wave `N`'s unattributed `leased` items bound to wave `N`. The
     recovery launch supplies `shard.head`, observed `worktree_head` and dirty
     status so the worker inspects `git log shard.head..HEAD` and `git status`,
     attributes or completes only unfinished wave `N` items and submits
     `wave_complete` without rerunning earlier committed waves.
   - **Clean worktree at `shard.head` with zero attributed wave `N` items:**
     All `leased` items for wave `N` return to `pending` (or `failed` with
     `sweep_eligible = 1` if `isExceptionSweep`) so the next launch re-leases
     them cleanly.
5. **Never roll back committed work:** Committed `done`, `approved` and
   `skipped` items are never rolled back by crash reconciliation. Only a `wave`
   reviewer `changes` verdict on wave `N` re-opens wave `N`'s `done` items
   (`wave_number = N`), leaving waves `< N` `approved` and untouched.
6. **Report idempotency:** Replaying an identical `wave_complete` for the active
   `(run.instance, wave_number)` returns the stored acceptance idempotently
   without re-applying item updates. A conflicting report for the same
   `run.instance` is rejected.

## Wave paging and thread rotation

### Scratch wave materialisation

When a shard in `working` is ready to launch a wave, the engine:

1. Checks whether `shard.current_wave` still has unfinished `leased` items from
   a partial-wave or dirty recovery:
   - **Resuming interrupted wave `N`:** keeps `current_wave = N` and leases the
     existing `leased` items of wave `N` (including any already-attributed
     `done`/`skipped`/`failed` items of wave `N` in `completedInWave` metadata
     inside `wave.json` so the worker and wave reviewer retain the full wave
     boundary).
   - **Starting a fresh wave:** only once all items in `shard.current_wave` are
     settled (and, in `wave` mode, `shard.head == shard.reviewed_head.unwrap_or(shard.base_head)`),
     allocates `current_wave = shard.current_wave + 1` and selects up to
     `waveSize` items (ordered by `ordinal ASC`), marking them `leased` with
     `wave_number = current_wave`:
     - **Normal waves (`sweep_started == 0`):** selects items where
       `state = 'pending'`.
     - **Exception sweep (`sweep_started == 1`):** selects items where
       `state = 'failed' AND sweep_eligible = 1`, atomically clearing
       `sweep_eligible = 0` as they become `leased`.
2. Writes a read-only (`0o444`) slice manifest to the run's scratch directory at
   `<scratch-root>/r/<12-hex>/wave.json`:

```json
{
  "version": 1,
  "taskId": "t-...",
  "reference": "owner/repo#N",
  "shardIndex": 0,
  "shardCount": 4,
  "waveNumber": 3,
  "isExceptionSweep": false,
  "baseHead": "<40-hex>",
  "prevWaveHead": "<40-hex>",
  "completedInWave": [],
  "items": [
    {
      "ordinal": 20,
      "id": "docs/api/auth.md",
      "shardKey": "docs/api",
      "payload": { "path": "docs/api/auth.md", "operation": "update-links" },
      "priorAttempts": 0,
      "priorNote": null
    }
  ]
}
```

The worker prompt contains only the held brief, shard coordinates, branch name,
`prevWaveHead`, the path to `wave.json` and the authenticated `nucleus report
--ticket <path>` callback command. Prompt size stays constant regardless of
manifest size.

### Worker checkpoint protocol (`wave_complete`)

At the end of a wave, the worker commits its changes locally on the shard branch
(including the `Nucleus-Wave-Checkpoint` commit trailer, leaving the shard
worktree clean) and sends `wave_complete` on stdin to `nucleus report --ticket
<path>`:

```json
{
  "wave_complete": {
    "wave": 3,
    "head": "FULL_40_HEX_SHA",
    "done_ids": ["docs/api/auth.md", "docs/api/users.md"],
    "skipped": [{ "id": "docs/api/legacy.md", "reason": "already migrated" }],
    "failed": [{ "id": "docs/api/broken.md", "reason": "invalid YAML frontmatter" }],
    "context_pressure": false,
    "summary": "Migrated 2 files, skipped 1, failed 1 in wave 3."
  }
}
```

Acceptance checks:

- `wave` matches `shard.run.wave_number`.
- `done_ids`, `skipped[].id` and `failed[].id` are disjoint and cover every
  remaining `leased` item in that wave (no unknown or omitted item IDs; items
  already attributed from an earlier partial commit of the same wave stay
  recorded at their original commit).
- `head` is a 40-hex SHA matching the verified clean shard worktree `HEAD`. When
  `done_ids` is non-empty, `head` must descend from `shard.head` (`prevWaveHead`);
  when all remaining items were `skipped` or `failed`, `head == shard.head` is
  accepted without creating an empty commit. Rework normally requires a new
  commit. When the reviewer reported `no_code_defect`, include
  `code_changed: false` to explicitly submit the same head for re-review.

Committed `done` items record `commit_sha = head` and `wave_number = wave`.
`skipped` and `failed` items record their `note` (`reason`) and `wave_number`;
`failed` items increment `attempts`.

### Thread rotation and worktree reuse

- **Worktree and branch reuse:** A shard allocates `<work-root>/<task_id>/s{shard_index}`
  and branch `ns-{task_id}-s{shard_index}` once on its first launch and reuses
  them across every wave, wave review, rework round and exception sweep until
  shard closeout.
- **Scheduled rotation (`rotateEveryWaves: K`):** `waves_since_rotation`
  increments on each completed wave. When `waves_since_rotation >= K`, the next
  wave launch clears the shard's retained worker thread binding (and, in `wave`
  mode, the retained wave-reviewer thread binding on the same cadence) so T3
  spawns a fresh child thread under the task's ACP session and resets
  `waves_since_rotation = 0`.
- **Context-pressure rotation:** If the worker sets `"context_pressure": true`
  in `wave_complete`, or if a run hits a host context-limit / assignment-size
  boundary, the engine forces thread rotation on the next launch without
  charging a failed `attempts` count.
- **Profile-change rotation:** Per [Spec 070 ruling 9](070-small-engine.md#rulings),
  any profile change (such as a [Spec 052](052-usage-level.md) climb or an
  elevated `exceptionSweep` profile) starts a fresh child thread.

## Review modes (`final` vs `wave`)

### `final` mode (default)

1. All waves (plus any exception sweep) execute sequentially on the shard branch.
2. When no `pending`, `leased` or sweepable `failed` items remain:
   - If `shard.head == shard.base_head` (zero committed code changes) and
     `failed == 0`, no PR is needed; the shard moves directly to `done`.
   - With failed items and zero committed changes, Cut 2 leaves the shard
     blocked, keeps its checkout, and shows the failed count on the parent.
     The planner can read the failures in the task history, submit a corrected
     manifest, and cancel the blocked batch. Cut 3 adds the exception
     disposition and guided retry.
   - With committed changes, the shard enters `pr_publishing`: its retained worker pushes
     `shard.branch` to `origin`, opens **one non-draft PR** targeting `task.base`
     with a structured corpus summary (`done`, `skipped`, and any remaining
     `failed` items), and reports standard `{"work": {"head": "<shard.head>",
     "url": "...", "summary": "..."}}`.
3. Nucleus verifies the clean worktree and open PR at `shard.head`, then runs
   standard [Spec 070](070-small-engine.md) exact-head `pr_reviewing`, revision
   rounds, required GitHub checks and exact-head merge + closeout.

### `wave` mode (opt-in)

1. After wave `N` settles all leased items (`wave_complete` or attributed full
   wave recovery) with resulting `shard.head`, let `prev_reviewed_head =
   shard.reviewed_head.unwrap_or(shard.base_head)`:
   - If `shard.head == prev_reviewed_head` (zero committed code changes across
     all of wave `N`, including any recovered partial commits), the shard skips
     `wave_reviewing` and advances directly to the next wave or sweep.
   - If `shard.head != prev_reviewed_head`, the shard enters `wave_reviewing` on
     `prev_reviewed_head..shard.head` (covering every commit made in wave `N`,
     including recovered partial-wave commits even when a continuation run made
     no additional commits).
2. Nucleus dispatches an independent reviewer (`role: Reviewer`, selected per
   [Spec 052](052-usage-level.md) and [Spec 070 ruling 64](070-small-engine.md#rulings))
   in the shard's read-only worktree, bounded to
   `git diff <prev_reviewed_head>..<shard.head>` and the full wave `N` item
   slice (`completedInWave` plus `items` in `wave.json`, i.e., every item with
   `wave_number == N`), and returns a standard review report (`head: shard.head`,
   `decision: approve | changes`, `summary`, `finding_titles`, optional
   `no_code_defect`). Nucleus waits for the reviewer to settle and verifies
   the checkout is clean at the bound head before applying the verdict.
3. On **`changes`:**
   - The shard enters `wave_changes`. **Every `done` item in wave `N`**
     (`wave_number == N`, including any recovered partial-wave items) is
     re-leased for rework, while items from earlier waves `< N` remain
     `approved` and `shard.reviewed_head` stays at `prev_reviewed_head`.
   - The worker resolves the findings locally on the shard branch, commits
     `wave_head'` (or reports `code_changed: false` when `no_code_defect` holds
     per [Spec 070 ruling 76](070-small-engine.md#rulings)) and submits
     `wave_complete` for wave `N`. The wave reviewer re-checks
     `<prev_reviewed_head>..<wave_head'>`.
   - [Spec 052](052-usage-level.md) reviewer step-up and [Spec 070](070-small-engine.md#faults)
     `attempts` caps apply per wave review round.
4. On **`approve`:**
   - Nucleus atomically promotes every `done` item in wave `N` (`wave_number == N`)
     to `approved`, sets `reviewed_head = shard.head` and `reviewed_wave = N`,
     and returns the shard to `working` for the next wave (or exception sweep).
5. **Satisfying the shard PR's exact-head review gate and formal publication:**
   - Once the final wave (including any exception sweep wave that committed
     changes) is approved, `shard.reviewed_head == shard.head` and every
     committed item is `approved`.
   - In `pr_publishing`, the worker pushes `shard.branch` at that **exact
     unchanged** `shard.head` and opens the shard PR (`work: { head, url,
     summary }`).
   - When Forge observes the open non-draft PR with `pr.head == shard.reviewed_head`,
     `pr.base == task.base` and no unapproved items remaining, Nucleus **must
     still execute the mandatory formal review-publication contract** of
     [Spec 070 ruling 38](070-small-engine.md#rulings) before applying the
     approval or entering `merging`:
     - Verify that the configured reviewer GitHub account is distinct from the
       PR author (`SameAuthor` blocks and waits for Settings repair, never
       approving as the PR author).
     - Record one journaled `ReviewIntent` for `(task_id, shard_index, pr,
       head = shard.reviewed_head, verdict = Approve)` carrying the composite
       wave-review summary, deterministic marker and effective reviewer GitHub
       user ID.
     - Post the formal GitHub `APPROVE` review at exact `shard.reviewed_head`
       and verify the published review's `id`, `author`, `head`, `state`
       (`APPROVED`) and `body` marker before committing the shard verdict as
       `Reviewed { head: shard.reviewed_head, decision: Approve }` and advancing
       to `merging`.
     - Handle uncertain or failed publication (5xx/lost POST) with the exact
       ruling 38 grace window, marker inventory, 10-minute third-attempt backoff
       and `ReviewPublicationBlocked` wait (`Move to review`), and recheck the
       published approval before merge.
   - **Invalidation on any head change or history rewrite:** If `pr.head !=
     shard.reviewed_head` for any reason—including any rebase onto a moved base,
     merge-base update, conflict resolution or post-approval check fix—the
     wave-review watermark is invalidated (`reviewed_head` cleared for PR
     gating). Because rebasing rewrites history and can resolve conflicts in
     earlier waves, reviewing only a delta diff from the old `reviewed_head` is
     unsafe; the shard enters `pr_reviewing` for a **fresh exact-head review of
     the resulting PR (`base..pr.head`)** in its new base context, followed by
     formal review publication under ruling 38.

## Per-item failures and exception sweep

### Non-blocking tracking

- Items reported in `skipped` enter `skipped` with their `note` and never trigger
  rework or block subsequent waves.
- Items reported in `failed` enter `failed` with their error `note` and
  incremented `attempts`; they do not block later waves on the shard.

### End-of-shard exception sweep

Once `pending == 0` and `leased == 0` on a shard (and, in `wave` mode, any
pending wave review has approved):

1. If `exceptionSweep.enabled == true`, `shard.sweep_started == 0` and at least
   one item on the shard is `failed`:
   - In one atomic transaction, Nucleus sets `shard.sweep_started = 1` and
     marks every `state = 'failed'` item on that shard with `sweep_eligible = 1`
     (retaining `state = 'failed'`, `attempts` and prior `note`).
   - While `shard.sweep_started == 1`, wave paging selects only items with
     `state = 'failed' AND sweep_eligible = 1` (ordered by `ordinal ASC`, up to
     `waveSize`), clearing `sweep_eligible = 0` when leased into a sweep wave
     (`isExceptionSweep: true`).
   - Sweep waves use `exceptionSweep.complexity` and
     `exceptionSweep.profileRequest` when configured (starting a fresh worker
     child thread when the profile changes).
   - Fixed items move to `done` (and in `wave` mode go through `wave_reviewing`
     -> `approved`). Items that fail again during the sweep stay `failed` with
     `sweep_eligible = 0`, updated `note` and incremented `attempts`—so they are
     never re-selected in the same sweep and cannot starve later eligible
     exceptions.
   - If a sweep wave is interrupted by a crash before reporting, crash
     reconciliation follows the same partial-wave protocol after fencing the
     old run:
     - When **zero** items of that sweep wave were attributed and the worktree
       is clean at `shard.head`, its `leased` items return to `state = 'failed'`
       with `sweep_eligible = 1` so they are re-leased once on the next launch.
     - When **any** item of that sweep wave was attributed (or unattributed
       commits/dirty changes exist), remaining unattributed items stay `leased`
       in `current_wave = N` (never restoring `sweep_eligible = 1` or advancing
       to wave `N + 1`) so the continuation settles wave `N` and, in `wave`
       mode, reviews the full `prev_reviewed_head..shard.head` sweep wave before
       proceeding.
2. When `count(state = 'failed' AND sweep_eligible = 1) == 0` and
   `count(state = 'leased') == 0` (or when `exceptionSweep.enabled == false`):
   - **Zero `failed` items remaining:** The shard proceeds autonomously to PR
     publication, review/approval, merge and closeout. Any `skipped` items are
     listed in the PR body and final task report. Nucleus queues an informational
     **Batch Exceptions** notice for the responsible planner before review or
     no-commit closeout. The shard proceeds while the notice is delivered.
   - **One or more `failed` items remaining:**
     - If `shard.head != shard.base_head`, the shard still publishes its PR with
       all `done`/`approved` work and includes a **Batch Exceptions** section
       listing every `failed` item ID, attempt count and error note.
     - Nucleus opens a planner `Question` on the shard (`BatchExceptions`)
       surfacing the unresolved `failed` items and offering two explicit choices:
       1. **Proceed with exceptions:** allow the shard to finish review/merge (or
          close as `done` if `shard.head == shard.base_head`) while preserving
          the unresolved `failed` item list in the final task report and planner
          completion notice. Answer with `accept HEAD REASON`, using the head
          from the shard question.
       2. **Retry failed items with guidance:** supply planner instructions (`work
          TEXT`), marking the remaining `failed` items on that shard with
          `sweep_eligible = 1` for one more finite guided sweep pass. If the PR
          already exists, the worker updates it with the new head and summary.
          The planner notice names the shard reference for both answers.

## Interaction with existing Nucleus systems

- **Slot and weight accounting:** A shard reserves a dispatch slot before its
  first visible step—moving from `queued` to `working`, creating its T3 parent
  thread or allocating its checkout. Shards beyond the available slots stay
  `queued`, wait for capacity, and leave nothing in T3 or on disk until a slot
  frees; a shard that loses its slot before launching returns to `queued` and
  releases any already-created thread or checkout through the ordinary paths.
  Startup before the first host observation reports `starting` rather than
  `host_unknown`. Every non-terminal shard with an active slot reservation or a
  live/sent run occupies **one active slot** under `totalSlots`,
  `projectDefaultSlots` / `projectSlotOverrides` and (when `queue.weight ==
  heavy`) `heavySlots`, plus one managed checkout toward the project's `2 *
  project_limit` workspace budget ([Spec 070 ruling 8](070-small-engine.md#rulings)).
  Fair-share arbitration ([Spec 070 ruling 68](070-small-engine.md#rulings))
  counts active shard slots per project and dispatches waiting shards by
  `(promoted, project_running_count, weight, admission_order, shard_index)`.
- **Wall-time allowance:** A batch task's allowance budget scales with
  `effective_shards` (`effective_shards * base_allowance` from
  [Spec 070 ruling 17](070-small-engine.md#rulings)), raising a single task-level
  `Allowance` extension question when spent.
- **Exact-head merge and closeout:** Each shard PR passes through
  [orchestration merge gates](../contracts/orchestration.md#merge-and-closeout)
  and [terminal workspace cleanup](../contracts/orchestration.md#terminal-workspace-cleanup)
  independently (`merge_attempts` and `CheckoutCleanup` keyed by `(task_id,
  shard_index)`). Task-level `cancel` revokes all active shards; `hold` /
  `release` pauses/resumes new shard launches.
- **`next` and detail projections:** `nucleus next REF` and `GET /v1/tasks/{id}`
  include a `batch` summary (`totalItems`, item state counts, `reviewMode`,
  `shardCount`, `shardStates`) and per-shard rows (`shardIndex`, `phase`,
  `currentWave`, `reviewedWave`, `reviewedHead`, `head`, `pr`, `itemCounts`,
  `activeRole`, `waitReason`, `question`). `shardStates` counts `running` (an
  active run, or an admitted shard between launches), `waitingCapacity` (live
  slot accounting, even before the shard's pass records a stored wait),
  `queued`, `inReview` (wave or PR review), `done` (done or cancelled), and
  `blockedOrError`. The per-shard `waitReason` uses the same classification,
  so it matches the counts. Shard-targeted CLI commands
  (`answer`, `move`, `recheck`) accept `--shard <INDEX>` when multiple shards
  need action.
- **ACP session & Board visibility:** All shard worker/reviewer threads stay
  child threads under the batch task's single ACP session ([Spec 070 ruling 6](070-small-engine.md#rulings)),
  labelled `Shard {i} · Wave {n}` / `Shard {i} · Exception sweep`. New role
  starts record that label. Legacy cards whose wave or sweep status cannot be
  proved show `Shard {i}` rather than guessing from the current shard state.
  The Board list card shows aggregate batch progress (`S shards · done/total items` and
  exception count when `failed > 0`), and the [Spec 071](071-detail-views.md)
  detail view adds a compact aggregate progress bar and per-shard status table
  inside the Progress card without introducing tabs.

## Delivery cuts

Spec 073 establishes the design baseline. Implementation proceeds in four cuts
matching the `batch-tasks` lane, respecting the
[production Rust line counts](070-small-engine.md#production-rust-line-counts):

1. **Cut 1 — Admission, manifest validation and durable store:**
   Add `queue.batch` to `BriefPolicy`, manifest JSON validation and deterministic
   `shardKey` partitioning in `nucleus-core`, SQLite `batch_configs` /
   `batch_shards` / `batch_items` schema migration and queries in `nucleus-store`,
   CLI `nucleus task.add --manifest` and MCP `task_add` manifest admission.
2. **Cut 2 — Wave paging, shard scheduler, thread rotation and `final` PR lifecycle:**
   Add per-shard pure lifecycle transitions, multi-shard worktree/branch
   management in `nucleus-work`, scratch `wave.json` materialisation,
   authenticated `wave_complete` handling, scheduled/context-pressure thread
   rotation, per-shard slot/weight accounting, crash reconciliation and
   `final`-mode shard PR publication, review, merge and closeout.
3. **Cut 3 — Opt-in per-wave review and end-of-shard exception sweep:**
   Adds `wave_reviewing` / `wave_changes` local diff review (`prev_reviewed_head..wave_head`),
   `reviewed_head` watermark advancement, mandatory formal GitHub review
   publication under ruling 38 for unchanged `pr.head == reviewed_head` (with
   full-PR `pr_reviewing` fallback on any divergent or rewritten head),
   finite `sweep_eligible` `exceptionSweep` waves with optional elevated
   `complexity`/`profileRequest`, and unresolved-exception planner attention and
   PR summaries.
4. **Cut 4 — Projections, ACP/CLI controls and Board progress visibility:**
   Expose `batch` aggregate and per-shard projections in `nucleus next` and
   task detail APIs, add `--shard N` support for shard-scoped `answer` / `move`
   / `recheck`, format shard/wave role cards in `nucleus-acp`, and render batch
   progress and per-shard status in the Board task card and detail view.

## Acceptance oracle

- A manifest with 1,000+ items admits via `nucleus task.add --manifest` or MCP
  `task_add` without inflating `tasks.brief` or hitting T3 assignment limits;
  each wave materialises `<= waveSize` items to `wave.json` (`0o444`) in run
  scratch.
- Items sharing a `shardKey` always land on the same shard; a `S`-shard task
  runs at most `S` concurrent slots and honours project, heavy and fair-share
  slot limits; mixed shard phases map deterministically onto `tasks.phase`
  while keeping any blocked, errored or question-waiting shard visible in
  `TaskAttention` and `next`.
- Killing or restarting the engine mid-batch fences the prior run as quiescent
  before reconciling, attributes committed waves via Git trailers/checkpoints
  without rerunning committed items, keeps the same `current_wave` and
  `reviewed_head` across partial-wave recovery until all items settle, preserves
  dirty/unattributed trees on the exact wave and re-leases only unattributed
  items when zero items of that wave were committed.
- Under `reviewMode: final`, each shard executes all waves locally and opens
  one PR for standard exact-head review and merge.
- Under `reviewMode: wave`, each wave with `shard.head != prev_reviewed_head`
  undergoes independent review on `prev_reviewed_head..shard.head` (covering
  both recovered partial-wave commits and continuation commits); `changes`
  reworks every `done` item in that wave, `approve` promotes all wave `N`
  `done` items and advances `reviewed_head`, an unchanged final PR head still
  publishes and verifies a formal GitHub `APPROVE` review under ruling 38
  before merging, and any rewritten or divergent PR head triggers a fresh
  exact-head review of the full PR (`base..pr.head`).
- `skipped` and `failed` items never stall normal waves; each original `failed`
  item is leased at most once per `exceptionSweep` via `sweep_eligible` (using
  configured elevated complexity/profile when set). On an interrupted sweep
  wave, `sweep_eligible = 1` is restored only when zero items were attributed
  and the worktree is clean; a partially committed sweep keeps remaining items
  `leased` in `current_wave` and `reviewed_head` unchanged until settled and
  wave-reviewed. Still-failing items appear in the PR summary, final report and
  planner attention (`BatchExceptions`).
