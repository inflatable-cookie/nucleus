# Release

## Changelog fragments

Pull requests add `changelog.d/<task-number>-<slug>.<type>.md`, with type
`added`, `changed`, `fixed`, `removed` or `security`; they do not edit
`CHANGELOG.md`'s `[Unreleased]` section. When cutting a release, collect and
review the fragments, curate their entries into a dated version section in
`CHANGELOG.md`, leave an empty `[Unreleased]`, and remove the folded fragment
files in the same release change. The folded changelog is that change’s release
record; it needs no additional fragment. This keeps parallel pull requests from
contending on the shared changelog.

## Engine release packages

On Apple Silicon, `effigy engine:package -- /absolute/output-directory`
requires Python 3 and a clean checkout with all tracked inputs visible to Git.
Use `--source /absolute/clean-checkout` to build another revision. The build
uses the Rust lockfile and the source revision's web dependencies and skill.
The packager signs the binary with the available Apple Development identity
and the identifier `com.inflatable-cookie.nucleus`. When multiple Apple
Development identities are available, set `NUCLEUS_CODESIGN_IDENTITY` to the
certificate fingerprint shown by `security find-identity -v -p codesigning`.
Reuse the same certificate across releases so Keychain can recognize the engine.

After signature verification, the packager writes
`nucleus-v<version>-aarch64-apple-darwin.tar.gz` and its `.tar.gz.sha256`
sidecar. The archive holds `nucleus`, `nucleus.sha256`, the browser bundle
under `board-assets/`, the planner skill and its reference files under
`skills/nucleus/`, and `release.json` at its root. The metadata records the CLI
crate version, source commit and platform.

Staging and installation share the same unpacker. It checks the archive and
binary digests, complete contents and platform before publishing the release
directory atomically. It refuses links, unexpected paths, an existing release
and a destination that changes during staging. Install from an archive and
sidecar obtained through a trusted channel.

## Local staging and activation

From a clean checkout of the intended revision with web dependencies installed,
export `NUCLEUS_SCRATCH_ROOT` to an existing scratch directory, then run
`effigy engine:stage -- /absolute/builds-root`. Pass the active builds root shown
in Storage. This is the Barge builds class when placement is enabled and no
explicit override is set. The builds root must already exist. Staging builds a
temporary archive and installs an inactive release without changing running
processes or launcher definitions.

To install an existing package, keep its `.sha256` sidecar beside it and run
`effigy engine:install -- /absolute/archive.tar.gz /absolute/builds-root`.
With Node.js and Python 3 available, the equivalent direct command is
`node scripts/install-engine-release.mjs /absolute/archive.tar.gz /absolute/builds-root`.
Both use the [release format and checks](#engine-release-packages) and install
under `<builds-root>/releases/<git-sha>/`.

For a roll, an authorized operator activates the staged release with
`<builds-root>/releases/<sha>/nucleus release activate <sha>`, then checks the
board. After a UI change, check it in the operator's dark theme. Add `--home` for a
non-default engine home. The engine address, ACP key path and serve launcher
path come from the installed ACP launcher; follow [T3 setup](../../../engine/README.md#set-up-t3)
first. Configure each provider to discover the managed skill link
`<engine-home>/skills/nucleus` once. Assignments carry the worker and reviewer
run protocol; the skill covers planning. The engine upgrades a schema 14 or
later database and refuses an older one by name. Schema upgrades follow the
[forward-only recovery policy](../specs/070-small-engine.md#parent-delivery-storage-and-upgrade).

Run [milestone QA](milestone-qa.md) against a published main commit. Keep
artifacts and private validation evidence in the configured scratch location.
Staging writes the release to the builds root.

The engine owns activation
([Spec 070 rulings 92 and 99](../specs/070-small-engine.md#rulings)).
`release activate` uses a verified copy under `<engine-home>/releases/<sha>/`.
When a copy is needed, it checks the staged release, copies the payload and
release metadata byte for byte, verifies the copied binary's checksum, and
publishes the owner-only directory by atomic rename after syncing it.

Activation pauses Dispatch, points both launchers, the
`bin/nucleus-engine-runtime` link and the managed skill link at the installed
copy, then restarts through `ensure` and checks the listener, schema and board
assets. After health verification it restores the earlier Dispatch mode and
keeps up to three installed releases, including the active and previous releases.
Pruning applies only under the engine home. Run assignments issued by an
installed release use the runtime link for reports so their commands survive
pruning. The first activation also tries to keep a local copy of the release
that was serving from the builds root.

A failed swap restores the earlier launchers and links. If startup or health
verification fails, activation tries to restore the earlier engine and Dispatch
mode when it can identify the prior release and the database schema has stayed
the same. If recovery cannot complete, Dispatch stays paused. Engine startup
reconciles interrupted runs. Keep T3 and its daemon running.

`release rollback [<sha>]` uses the installed copy first, including when the
builds volume is offline. Run it through
`<engine-home>/bin/nucleus-engine-runtime` when using the installed CLI. It
defaults to the release serving before the current one. If that copy is absent,
a staged release can supply it. Releases built before ruling 99 may still
require their builds volume at startup. Both commands refuse a release whose
schema is older than the database.
Restoring an older database is an operator-directed recovery with dispatch held
until the later native effects are reconciled. See
[engine store recovery](../operations/restore.md).

## Public releases

Publishing, changing repository visibility and editing CI or release workflows
require operator authorization. Keep fixtures synthetic and private evidence out
of the published tree. Preserve the original tag and assets of a published
release. The Rust release model is [Spec 070 ruling 39](../specs/070-small-engine.md#rulings):
per-platform archives on GitHub Releases through Effigy's pipeline. `engine/Cargo.toml`
is the version source. Effigy folds fragments and updates the workspace and
package versions. A repository-owned pre-gate stages both lockfiles for the same
preparation commit. Its journal restores them if preparation fails or is
interrupted; recovery refuses unexpected edits.

A release runs `effigy release:run -- run` from a clean source commit. Resume
with `effigy release:run -- resume <run>`. The wrapper recovers any interrupted
lockfile preparation before invoking Effigy. After lockfile recovery, abort the
unpublished run with `effigy release:run -- abort --yes` before starting again.
Its certify gates require exactly one successful manual `ci.yml` run for the source commit, then
run `effigy qa` and `effigy engine:machete` on the prepared commit. Certify
captures the signed archive and checksum. One publish approval covers the tag
and GitHub Release. Existing incomplete or conflicting assets stop reconciliation;
never move tags or overwrite assets. Verification downloads the published assets
and installs them into scratch using the shared unpacker. CI does not publish.

A Homebrew tap waits until Nucleus is ready for other people to use.

## Historical TypeScript runtime package

The macOS arm64 v0.1.0 package and its installer belonged to the retired
TypeScript engine. Its release and installation history is preserved in the
[release contract before retirement](https://github.com/inflatable-cookie/nucleus/blob/c1771a0651636cbf1a69e5309ea62fff055efd3d/docs/knowledge/contracts/release.md).
