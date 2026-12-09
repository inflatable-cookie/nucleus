# Operator administration

These commands change engine-wide settings, the project registry or operator
credentials. Use them only on the operator's instruction, from a verified
planner thread in an active project. Each reads a `REVISION` that the matching
`get` or `-preview` command returns. On a conflict, read again and check the
instruction still applies. After another failure or a lost answer, check the
current settings and `planner.actions` before retrying. Keep credentials,
pairing material and sensitive data out of reasons that other controllers read.
These commands are hidden from `nucleus --help`; list them with `nucleus help --all`.

## Project registry

`nucleus projects.get` reads the project IDs, the repository entries and
`settings.revision`.

- `nucleus project.update PROJECT REVISION --reason TEXT` reads one project
  object on stdin, in the shape of an entry from `projects.get`, and replaces
  that project's entry. Keep the existing repository
  entries in order. To re-register an explicitly removed origin, append its
  `origin`, absolute `path` and `base`. Nucleus verifies its T3 checkout on
  planner first contact or dispatch.
- `nucleus project.reassign ORIGIN DESTINATION REVISION --reason TEXT` moves a
  registered `owner/repo` to an active project by ID.
- `nucleus project.clear-planner PROJECT REVISION --reason TEXT` clears the
  project's message preference by ID and keeps its claim history.
- `nucleus project.remove-preview PROJECT` reads open tasks, checkout cleanup
  and the confirmation digest.
- `nucleus project.remove PROJECT DIGEST --reason TEXT` confirms removal of the
  project and its planning records, binding the confirming planner and reason to
  the removal receipt.

## Dispatch

`nucleus dispatch.get` reads the revision and current values.
`nucleus dispatch.set REVISION --reason TEXT` takes a JSON object naming only
the fields to change, such as `{"totalSlots":24,"heavySlots":4}`. Fields are
`mode` (`running`, `held`, `paused` or `stopped`, which ends running turns),
`usage` (`low`, `normal`, `high`, `extra_high` or `maximum`), `usageUntilMs` (a
time or `null`), `heavySlots`, `totalSlots`, `projectDefaultSlots`,
`projectSlotOverrides` (by project key; send the whole map),
`threadRetentionDays`, `threadRetentionIntervalHours` and `plannerModel`. An
`incomplete` Stop was saved but did not reach every run at the time; Nucleus
keeps retrying, so repeat the command to check it. Recorded outcomes never
change.

## Hosts and storage

`nucleus hosts.get` and `nucleus storage.get` read the revision plus current
active and proposed values. Both setters stage changes for the next start
without altering the running process's active endpoint or pinned roots.

- `nucleus hosts.set REVISION --reason TEXT` takes the field `t3`: `null` or
  `{"endpoint","credentialRef"}`, with a loopback HTTP/HTTPS URL and an
  environment key, never a raw secret.
- `nucleus storage.set REVISION --reason TEXT` takes `enabled`, `placement`
  (`internal` or `barge`), `workRoot`, `scratchRoot`, `buildsRoot`, `logRoot`
  and `retention`.

## Board pairing

`nucleus board.revoke-preview` reads the pairing revision.
`nucleus board.revoke REVISION --reason TEXT` revokes all paired board sessions,
pending links and codes.

## Profiles

`nucleus profiles.get` reads Profiles settings and their revision.
`nucleus profiles.set REVISION --reason TEXT` takes a JSON object with
`profiles`, `pausedGroups`, `pauseDetails` or any of them; each supplied field
replaces the whole value. `pausedGroups` names a paused group and
`pauseDetails` gives its operator reason and optional `retryAtMs`, the time it
returns at. Times are Unix milliseconds.

- `nucleus profiles.pause GROUP UNTIL_MS --reason TEXT` records a known provider
  reset.
- `nucleus profiles.pauses` reads current deadlines and their fallback groups.
- `nucleus profiles.clear-pause GROUP EXPECTED_UNTIL_MS --reason TEXT` clears an
  estimated pause after a top-up, with the exact deadline from
  `limitedGroups`, and only for a group listed in `fallbackGroups`.

## MCP client tokens (operator only)

The service accepts these routes from the operator only and refuses a planner's
call, so a planner never creates, lists or revokes a token. `nucleus
mcp.token.create NAME` prints a token once. `nucleus mcp.token.list` lists token
metadata and `nucleus mcp.token.revoke ID_OR_NAME` revokes one. The same actions
are in Board Settings → MCP Tokens. External HTTP clients connect
to the loopback `/mcp` endpoint with a Bearer token; local stdio clients run
`nucleus mcp` with `--token`, `--token-env VAR` or `NUCLEUS_MCP_TOKEN` and
`--endpoint`.
