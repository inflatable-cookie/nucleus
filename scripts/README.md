# Scripts

Run `effigy tasks` from the repo root to find a selector. Use the
[scoped checks](../AGENTS.md#validate) while editing. Full `effigy qa` belongs
to [milestone QA](../docs/knowledge/contracts/milestone-qa.md).

## Runtime Policy

- prefer `effigy` when it already covers the operation
- when repo-owned script logic is still needed, default to JavaScript or
  TypeScript run with Node (`node` for `.mjs`, `node --import tsx` or `tsx`
  for `.ts`)
- use `bash` only for thin glue or compatibility boundaries
- use `python` or another runtime only with a concrete technical reason

## Working Rule

Keep custom scripts small, readable, and clearly subordinate to the Effigy
task surface rather than growing a parallel workflow system.

## Layout

- `engine/nucleus-dispatch` routes the installed command to the Rust engine.
- `scripts/build-web.mjs` (`effigy engine:board-build`) builds the browser
  assets used in the staged release.
- `scripts/check-moves.ts` (`effigy check:moves`, run via `node --import tsx`)
  compares moved code between two refs. Every move PR in lane
  `nucleus-simplify` runs it and pastes the result.
- `scripts/count-engine-rust.py` (`effigy engine:lines`) and
  `scripts/engine-release-archive.py` use Python 3 (`count-engine-rust.py`
  requires Python 3.10+ and `tree-sitter`).
- `scripts/test-count-engine-rust.py` and
  `scripts/test-nextest-census-override.py` run under `effigy qa:engine-scripts`
  and `effigy qa`.

Node and `tsx` run the browser build, release packaging and installation, source
checks, acceptance proofs (`scripts/acceptance/`) and test runners (`npm test`
runs `tsx scripts/run-tests.ts`). Use the repository selectors for maintenance.
Live acceptance scripts mutate workspaces or GitHub; run them only for an
explicitly authorized acceptance scenario.

`effigy check:moves -- --shards <before> <after> <family>...` compares case
registration sites and verifies each revision has a complete shard layout.
