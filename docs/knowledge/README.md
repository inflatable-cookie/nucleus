# Knowledge index

Every topic has exactly one owning file. Link to it; don't restate it.

| Topic | Owner |
| --- | --- |
| Vision and non-goals | [vision.md](vision.md) |
| System shape: modules, trust boundaries, runtime | [architecture.md](architecture.md) |
| Durable rules | [contracts/](contracts/README.md) |
| Detailed design per capability, with acceptance oracles | [specs/](specs/README.md) |
| Local staging, release and recovery authority | [contracts/release.md](contracts/release.md) |
| Report-only milestone QA and its delivery record | [contracts/milestone-qa.md](contracts/milestone-qa.md) |
| Milestone scope, QA and release approval | [specs/075-milestones.md](specs/075-milestones.md) |
| Restore a verified store snapshot | [operations/restore.md](operations/restore.md) |
| Unexpected child termination: retained evidence and the attribution gap | [operations/unexpected-child-termination.md](operations/unexpected-child-termination.md) |
| Historical TypeScript module quality ratings and their rubric | [quality/code/retired/](quality/code/retired/README.md) |
| Open questions | [questions.md](questions.md) |

Product documentation lives outside `docs/knowledge/`:

| Product docs | Location |
| --- | --- |
| Project front page: what Nucleus is, install, getting started | [README.md](../../README.md) |
| Rust installation, board pairing and T3 setup | [engine/README.md](../../engine/README.md) |
| The Nucleus planner skill | [skills/nucleus/SKILL.md](../../skills/nucleus/SKILL.md) |

For approval and task admission, see the [held brief and instruction contract](contracts/orchestration.md#submission-and-instruction-source).
[Spec 070](specs/070-small-engine.md) governs the Rust engine. Use older specs
as design and migration evidence for their original implementations.

Current docs name current commands and source paths. `effigy qa:docs` checks
this with `scripts/check-doc-currency.mjs`: it skips `retired/` folders and
changelog history, and a line that labels itself removed or historical may keep
a retired name or missing path. Other missing paths in active specs are recorded
in `scripts/doc-currency-baseline.json`, which may only shrink.
