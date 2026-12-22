# Nucleus

The Rust service owns durable task dispatch, review, merge and closeout. T3
hosts the task's ACP thread and its worker and reviewer. The engine reconciles
mechanical faults from evidence. Questions about the work go to the task's
planner. A planning document cannot authorize execution.
Merging through Nucleus requires exact-head review, qualified owner acceptance
or recorded operator source acceptance. A responsible planner may accept an external merge of an ordinary brief.
Review-entry tasks need operator acceptance. Record the observed head and reason.
See the [external-merge contract](docs/knowledge/contracts/orchestration.md#owner-acceptance).

## Where things live

- Docs entry point: `docs/README.md`
- Knowledge (one owner per fact): `docs/knowledge/README.md`
- Open questions: `docs/knowledge/questions.md`
- Writing style for docs, PRs and reports: `docs/knowledge/contracts/writing-style.md`

The plan (lanes, their documents and their order), leads, papercuts, brief
drafts, tasks and status live in Nucleus, never in this repository. Read what's
next with `nucleus plan.get` (see the Nucleus skill, `nucleus`).

## Commands

- `effigy engine:fmt`, `effigy engine:check`, `effigy engine:clippy` and
  `effigy engine:nextest` — the Rust engine's format, check, lint and test selectors.
- Agents use the installed `nucleus` command from any directory (Tom, 2026-11-16); repository CLI files are internal.
- `effigy tasks` — task inventory; `effigy test --plan` shows the test shape.
- `effigy check` — TypeScript typecheck, type-aware lint, `oxfmt`, `knip` and publication gate.
- `effigy qa:docs` — docs checks.
- `effigy test:affected [base] [--run]` — active TypeScript tests near the change
  (against `origin/main` by default, at most 60; `--run` runs them).
- `effigy qa` — the full milestone board, including the Rust workspace,
  typecheck, docs and active TypeScript tests.

The browser board and its shared TypeScript code have active tests and a
typecheck. The Rust service serves the board and its API. See
[Spec 070](docs/knowledge/specs/070-small-engine.md#rulings).

Existing npm scripts stay package-native; do not add wrappers around Effigy.

## Changelog

Each pull request adds a Markdown fragment under `changelog.d/`, named
`<task-number>-<short-slug>.<type>.md`, where type is `added`, `changed`,
`fixed`, `removed` or `security`. Put the user-facing change in the fragment;
do not edit `CHANGELOG.md`'s `[Unreleased]` section. Release preparation folds
all fragments into the changelog and removes the folded files.

## Product rules

- Preserve task identity, callback authentication, exact-head review and merge
  gates, provider independence and durable side-effect intent. Unknown delivery
  is not permission to retry blindly.
- Keep the Nucleus skill here so Northstar stays independent of the agent host.
- Tasks needing attention stay owned until resolved or explicitly disposed of.
  Read the current wait, question and available commands with `nucleus next <id>`.
  A planner ruling is required for decisions about the work.

## Guardrails

- Preserve the live database, profiles, subscriptions, limits and pause state.
  Never edit the live database or silently reset exhausted groups.
- Never restart T3 or its daemon. Check UI changes against the built board
  before merge. The planner checks the installed board in dark theme after a roll.
  Never test light mode on the operator's display.
- Never leave uncommitted work in the registered checkout; it fences every
  agent's Nucleus CLI. Work in a separate worktree.
- Managed runs keep all run scratch and evidence inside their assigned run
  scratch root (allocated through Barge and reclaimed 7 days after task close),
  available to projects as `NUCLEUS_RUN_SCRATCH`,
  and never create folders elsewhere under the scratch namespace. Before tests,
  export the assigned test temp to `TMPDIR`, `TMP`, `TEMP` and
  `NUCLEUS_TEST_TMPDIR`, using one `export` statement per variable. Combining
  them in one command can expand later values from the previous `TMPDIR`. Older
  runs use their recorded scratch root for both. Outside a
  managed run, allocate scratch with `barge scratch new --label <what>` and
  release it with `barge scratch done <path>`; never create loose folders in a
  scratch area. If no scratch volume is available, stop without an
  internal-drive fallback. Service scratch follows the configured storage
  placement. Developer scripts that need `NUCLEUS_SCRATCH_ROOT` read it from
  the ignored `.agents.local.env`.
- Examples and fixtures are synthetic. Keep evidence in scratch and link it
  from PRs; never commit it. PR bodies must contain no local paths or private
  project names because they will be public.
- Never run `git stash`: `refs.stash` is shared by every worktree. Commit work
  in progress on the task branch. See the [orchestration contract](docs/knowledge/contracts/orchestration.md).
- Never edit a submitted brief; clarify in the owning spec, or resubmit and
  supersede.
- No release mutations, CI workflow edits or live acceptance runs that create
  GitHub or native application resources without operator authorization.
- Frontier runs only on an explicit per-role planner request with a reason at the
  Low, Normal and High usage levels (Spec 052). The request applies directly, with
  no operator sign-off (Tom, 2026-11-22). Automatic selection never picks Frontier
  at those levels.
- When a change alters what is true, update the owning knowledge file in the
  same PR. An operator ruling given in conversation goes into its owning file
  before the thread ends.

## Papercuts

File recurring friction with `nucleus item.add [PROJECT] papercut TITLE`.
Pass the description on stdin. There is no `PAPERCUTS.md`.

No Nucleus task may fix a single stuck state (Tom, 2026-10-14). A papercut
describes the stuck shape. Use the same engine decision for every task with that shape.
Check the current commands with `nucleus next <id>` and preserve exact delivery evidence
when the outcome of a send is uncertain. See [Spec 070](docs/knowledge/specs/070-small-engine.md#rulings).

## Validate

Before running the Rust `nucleus-service` tests, run `npm ci` in the repository
root. Its mounted-board tests need `jsdom`; they check that it resolves and
fail with `run npm ci in the repository root first` when it is missing. The
test harness does not install Node dependencies.

For Rust changes, run each selector once, with every affected crate, and keep
the selectors serial:

```sh
effigy engine:fmt
effigy engine:clippy -p nucleus-core -p nucleus-store
effigy engine:nextest -p nucleus-core -p nucleus-store
```

All affected crates in one `-p A -p B` invocation share one target directory,
so their common dependencies build once; a separate `-p` run per crate can
rebuild transitive or dev-only dependencies when selections differ. Declare
shared third-party dependencies once in `engine/Cargo.toml`
`[workspace.dependencies]` with the union of non-test features, and reference
them with `workspace = true` (keeping test-only features in
`[dev-dependencies]`).

The nextest run is unfiltered: a test-name filter or a subset of tests is
not validation evidence. A missing unfiltered run of every affected crate is
a review finding.

`effigy engine:check` and `effigy engine:clippy` both run `--all-targets`
without `--all-features`, so they resolve the same features as
`effigy engine:nextest` and `engine:clippy` adds the lint. Run `engine:check`
only where clippy cannot run. Crates whose fixture or test helpers are gated by
features (`loopback-fixture` in `nucleus-acp`, `nucleus-forge` and
`nucleus-hosts`; `test-util` in `nucleus-store`; `test-elide-fsync` in
`nucleus-core`) only compile those modules when `-p nucleus-service` (or a
workspace-wide run) pulls in their `[dev-dependencies]`.

Every crate validates on this host. Leave `--platform` unset, or pass
`--platform local` to be explicit. Do not pass `--platform any`: it asks Barge
for a machine and Barge sends the crate to a remote host whenever one is free.
That host has its own cold target and cache, so one task's validation splits
across two machines.

Name a Linux run only when the change touches `cfg(target_os)` or other
Linux-specific code, and run it once for those crates:

```sh
effigy --platform linux-x86_64 engine:nextest -p <crate> -p <crate>
```

Full workspace validation and `effigy qa` belong to
[milestone QA](docs/knowledge/contracts/milestone-qa.md), an ordinary
report-only task pinned to one published `main` commit.

Run `effigy check` once and `effigy qa:docs` when docs change. At the committed
head, run `effigy test:affected --run` once. It selects active TypeScript tests
through imports, test helpers and literal paths. The closest 60 files run and
the rest are deferred to milestone QA. Run it without `--run` to see the
selection and reasons. A missing or failing affected run is a review finding.

Use the printed failure summary to find failing files, then rerun each alone.
Use `effigy test:baseline <file>` for the `origin/main` comparison. The planner
checks UI changes in the installed bundle in dark theme after the roll.
