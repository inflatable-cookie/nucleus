# Standalone Nucleus service boundary

Status: approved

[Spec 070](../specs/070-small-engine.md) governs the Rust engine. This contract
owns the boundary between the local service, callers, browser and host. Task
transitions and side effects follow the [orchestration contract](orchestration.md).

## Boundary

One local Rust service owns the task store, planning and settings, scheduling,
run authentication, and task and host observations. The installed `nucleus`
binary provides `serve`, `ensure`, the ACP agent and the CLI. The browser board
uses the shared TypeScript client over the Rust API. T3 hosts the ACP rows and
runs. The core ACP task session owns the task protocol, while the host adapter
owns native thread creation, parenting, notices and presentation. See the
[Rust service](../../../engine/crates/nucleus-service/src/lib.rs),
[CLI](../../../engine/crates/nucleus-cli/src/main.rs) and
[ACP implementation](../../../engine/crates/nucleus-acp/src/lib.rs).

For a bound workspace, ACP `session/new` returns the binding ID followed by `~`
and a fresh 32-character lowercase hexadecimal nonce. `session/load` accepts
that format or the legacy bare ID for the same binding. Reader renewal checks
the canonical binding ID and task ID.

The service is the writer. Clients submit scoped commands and render the
service's recorded facts. A projection, possession of a task reference or a
source file opens no write authority.

## Transport and identity

The Rust API listens on loopback. Controller calls authenticate with a local
credential. A T3 call uses a separate caller credential and names its native
thread. On first contact and after loss of host observation, the service
verifies the exact active thread and checks its checkout when it has a
repository. Concurrent requests share one verification per thread and wait for
it outside the service state lock for up to 15 seconds. A broadcast waits for
its cold recipients concurrently. Up to four repository discoveries can run at
once.

Authority changes during verification require a fresh proof. A completed proof
can carry forward when its thread and exact route still match. Failed checks
have a five-second cooldown. A host reopen event clears a cached closure so
the thread can prove its route again. A reopen during verification invalidates
the older proof and allows a fresh check without a cooldown. If a settings
write or restore also fails, the waiting request receives the
storage error and a later request can start the fresh check. A later closure
still refuses enrollment. Checkout cleanup shares verification for saved
planner routes, including those in archived projects.
Enrollment leaves service state available during Projects writes and stops
using a revoked proof before saving the revocation. Enrollment rechecks the
proof before publishing the route to service state and restores the previous
registry at the written revision if the proof changed during the write.
If the restore fails, enrollment reconciles service state with the readable
registry and reports the storage failure to the waiting request.

A verified thread may work across projects under [Spec 070, ruling 65](../specs/070-small-engine.md#rulings).
The caller names the target when it differs from the thread's project or the
thread has no project. Commands that use operator authority have an explicit
operator check.
See the [controller boundary](../../../engine/crates/nucleus-service/src/web.rs)
and [project enrollment](../../../engine/crates/nucleus-service/src/enrollment.rs).

### External MCP server

[Spec 072](../specs/072-mcp-server.md) defines the shared MCP surface over
loopback Streamable HTTP at `/mcp` and `nucleus mcp` stdio. Both transports
require dedicated named client tokens and attribute writes to
`mcp-client:<id>:<name>`. MCP grants planner and task control only; it excludes
operator Settings, project administration, operator Inbox answers and
merge-hold overrides. HTTP retains this service's loopback Host and Origin
checks.

`nucleus bind-acp` attaches a reader scoped to one task. Every manual
attachment rotates the reader and clears any existing writer for that task.
Legacy read-only options still work. See [Spec 070, ruling 79](../specs/070-small-engine.md#rulings).

A manual binding issued by a T3 controller records the issuing thread so
the reader can reauthorize after proof loss or a restart, including from
a scratch folder without a planner binding. The service still reads existing
session records and verifies their credentials.

A report ticket belongs to one task and run. The endpoint authenticates the
bound instance before applying a report. A revoked or replaced run cannot report
as current. When a report-only run has a bound lane, its report ticket can read or
write that lane within its allowed operations, and read-only `lane.get` (including
`--version N` and `--versions`) can also read any pinned baseline lane named by
`queue.baselineLane` (restricted to the version and digest pinned at admission)
while writes stay bound to the delivery lane. An
implementation worker's ticket reads, and never writes, a lane its held brief
names (`queue.lane`, `queue.lanes` or `queue.reportLane`) in the task's project;
any other lane is refused with a named reason. These credentials grant no
controller access.
See [run tickets](../../../engine/crates/nucleus-service/src/ticket.rs),
[report-only delivery](../../../engine/crates/nucleus-service/src/report_only.rs)
and [callback custody](orchestration.md#runs-and-callbacks).

### Worker notices

`nucleus worker-notice PROJECT TEXT` uses the run ticket at
`POST /v1/runs/{task}/{instance}/notice`. The admitting planner may declare up to
four destinations in `queue.workerNoticeProjects`. Admission resolves each to
an active registry project ID and saves the IDs with the task. The field is
fixed at admission. Existing tasks without destinations grant no send access.

Only the current unrevoked worker for that task and run can send to one allowed
active project. The body contains `to` and `text`. The limit is 4,000 UTF-16 code
units after trimming and three distinct admitted notices per run across all
destinations. A retry with the pinned project ID and the same text returns the
existing receipt even if the project has been archived or removed. The planner
claim and mail queue determine delivery. A new notice to an unavailable
destination returns an error before queueing, with no planner launch. Delivery
includes the explicit text, canonical task and run identity, and the source
planner route for follow-up. Worker tickets grant no broadcast, reply,
controller or task-mutation authority through this path.

### Stage reports

`nucleus stage-report TASK --ticket PATH` reads the delivered report of a task
in an earlier phase of the caller's lane runway or a recorded prerequisite of
the caller. It uses the run ticket at
`POST /v1/runs/{task}/{instance}/stage-report` and grants nothing else. A
report-only phase returns its findings. An ordinary work phase returns the
worker's latest accepted work report: pull request URL, head and summary. It
counts as delivered whether or not the forge still shows the pull request, so a
phase closed with `done` without one stays readable. A work report recorded
before whole reports were kept reads its reported pull request URL and history
summary, with a null head, because that engine did not record the reported
head. An observed pull request head is never presented as the reported head.

An unrelated task outside an earlier runway phase, including the caller's own
task, is refused with 403. An eligible task with no delivered report returns
404. Role prompts name delivered prerequisites and the delivered tasks of the
nearest earlier phase that has one, each once, with this command on one line.
They offer only references that resolve to the eligible task. The report body is
never attached to the prompt.

### Run papercuts

`nucleus papercut --ticket PATH TITLE` (reading the description from stdin) uses
the run ticket at `POST /v1/runs/{task}/{instance}/papercut` to file an open
papercut in the task's own active project. Only the task's current unrevoked
worker or reviewer run can call it. The stored item records the source task
reference and role (`sourceTask` and `sourceRole`, shown as `authorLabel` on
the board and in `item.list`). Retries with the same run instance, title and
description return the existing papercut without creating another.

The route grants nothing else: no leads, no edits, no promotion, no lane
assignment, and no access to other projects. Unknown body fields, blank titles,
archived or removed projects, and revoked, replaced or invalid run tickets are
refused. Role prompts name this one-line command once for friction outside the
task's scope.

### Host identity registry

T3 is the integrated host. Planner first contact verifies the exact thread and
can register its repository. A verified planner can admit a task or promote an
item for a registered repository in any active project. Admission matches the
registered origin, checkout and base to T3 and local Git. It saves a missing
T3 project binding at the checked Projects revision, with no planner enrollment
or claim at the destination. The repository keeps its project and the dispatching
thread receives task notices first. If that thread is gone, notices fall back
to a planner in the task's project. Send to planner remains available for
assessment. Unknown and incomplete host observations grant no new identity or
authority. See the [project registry](../../../engine/crates/nucleus-service/src/project.rs)
and [Spec 070 rulings](../specs/070-small-engine.md#rulings).

### Settings-only capacity writes (Tom, 2026-10-25)

Capacity and usage level change through the operator's Settings, or a
[planner action](#planner-actions). Settings domain writes require operator
authority and carry versions. Preserve unrelated
values when sending the next domain value. Provisioning and offline profile changes follow the
[release contract](release.md). The mode that gates all dispatch is a Dispatch setting. A task hold is a
separate recorded action. The engine reads Settings from the local snapshot.
Whenever a Dispatch save is installed or may have been published on disk, the
engine wakes relevant Settings readers (including paired boards' `settings`
streams) even if the request returns a post-persistence Stop delivery error or
an unconfirmed-publication error; pre-publication refusals stay quiet.
See the [Settings handlers](../../../engine/crates/nucleus-service/src/web/settings.rs)
and [validated domains](../../../engine/crates/nucleus-store/src/settings_domains.rs).

### Planner actions

[Spec 070 ruling 78](../specs/070-small-engine.md#rulings) lets planners take
operator actions on the operator's instruction. This covers Dispatch, Hosts,
Storage, Profiles and Projects settings, provider pauses, Inbox answers,
operator-owned merge holds and
[board session revocation](#local-web-board).

An action needs a verified planner thread attached to an active project, and a
reason of 1 to 4,000 characters after trimming. The actor is that thread, proved
again while the change is made. Threads with no project can't take these actions
([open question](../questions.md#may-a-planner-with-no-project-take-operator-actions)).

The engine records the actor, action, target, requested change, reason and time
as `pending` before the change. It then records one outcome: `applied`, `refused`
(nothing changed), `uncertain` (storage could not confirm the result) or
`incomplete`. If the first write fails, nothing changes. If the second fails, the
caller gets an error and the record stays `pending`. A recorded outcome never
changes. A settings request whose requested values already match the stored
state returns `changed: false` before the revision check and records nothing
(for Profiles, only when the revision also matches); after an unrecorded
outcome on Dispatch, Hosts or Storage, a retry is therefore a no-op and the
first audit row stays `pending` even though the change was saved.
Planner routes record a refusal when a recorded intent fails before making a
change, for example at a stale Projects revision. The archive and restore
events under ruling 75 record published flag changes. Unauthorized and
malformed requests aren't recorded. Every controller can read
the records, so keep credentials and other secrets out of action reasons.

A saved Stop which can't wake every run is `incomplete`, and the caller gets an
error. The scheduler and a repeated request retry the wake until it lands or
Dispatch leaves `stopped`, and a repeat returns the error until then. A new
process owes the wake again whenever the stored mode is `stopped`, whoever saved
it. Retries leave the record as it is: it describes the action when it ran.

`nucleus dispatch.get` reads the revision and values, and `dispatch.set
REVISION --reason TEXT` replaces each field named in a JSON object on stdin,
through the Settings revision check, validator and Stop effects. `hosts.get` /
`hosts.set REVISION --reason TEXT` and `storage.get` / `storage.set REVISION
--reason TEXT` follow the same revisioned pattern: `hosts.set` preserves the
loopback endpoint and credential-reference checks and rejects embedded URL
credentials, queries, fragments or non-key credential references before
recording audit intent; `storage.set` validates real volumes, placement and
retention while staging proposed roots without altering active pinned roots.

`nucleus decision.answer PROJECT ID OPTION --reason TEXT` records an answer to
an open Inbox decision. Ordinary decisions also accept `--answer TEXT` in place
of `OPTION`. Read the decision ID and exact option from `decision.list --pending`.
The planner route records the verified thread as the answer's author and passes
the reason into the decision. An already answered or withdrawn decision returns
a conflict. After a lost response or an audit error, read the decision and its
audit before taking further action. The asking planner's notice names who
recorded the answer, and a planner answering its own decision receives no echo.
The answer to a task gate grants only the authority bound to that decision. An
`applied` audit means the answer was recorded. With the native Inbox enabled,
merge questions are available as task decisions. See the [merge and closeout
contract](orchestration.md#merge-and-closeout) for when an answer takes effect.
`nucleus profiles.get` reads the saved profile and group settings and their
revision. `profiles.set REVISION --reason TEXT` replaces each field named on
stdin (`profiles`, `pausedGroups` or `pauseDetails`) at that revision. A stale
revision returns a conflict. The audit records the field names, leaving profile
notes and native feature values in settings. `pausedGroups` names a paused
group; `pauseDetails` carries the operator's reason for it and, when they set
one, the retry time the group returns at, as `retryAtMs`. A detail never pauses
a group by itself, a resumed group keeps no detail, and a group paused with a
retry time launches again at it.

`nucleus profiles.pauses` shows the active deadlines in `limitedGroups` and
identifies estimates in `fallbackGroups`. `profiles.pause GROUP UNTIL_MS
--reason TEXT` records a known configured group's provider reset. An equal or
later authoritative deadline is already in effect.
`profiles.clear-pause GROUP EXPECTED_UNTIL_MS --reason TEXT` clears a reported
or estimated provider limit if its exact deadline still matches. The clear
leaves any pause in `pausedGroups` in effect. A changed deadline or a repeat
after a clear returns a conflict. Deadlines use Unix milliseconds.

`nucleus projects.get` reads the Projects settings and revision. A planner can
update one project registration with `project.update PROJECT REVISION --reason
TEXT`, using a complete project entry on stdin. The update uses the same rules
as Settings. Existing repositories retain their order and verified T3 routes.
An explicitly re-added origin must have a completed removal receipt and passes
through normal first-contact verification before it can dispatch again.
`project.reassign ORIGIN DESTINATION REVISION --reason TEXT` moves a registered
repository and its bindings to an active project. `project.clear-planner PROJECT
REVISION --reason TEXT` clears the message preference and retains claim history
and replacement notices. `project.remove-preview PROJECT` reads open tasks,
unresolved [retained closeout obligations](orchestration.md#terminal-workspace-cleanup)
and a fresh confirmation digest (`GET
/v1/planner/settings/projects/{project}/removal`), and `project.remove PROJECT
DIGEST --reason TEXT` confirms removal (`POST` on the same path) with the same
active-task, repository-binding, tombstone and replay checks as operator
removal. Both routes bind the digest to the observed checkout obligations and
recheck them in the removal transaction. After resolving cleanup, read a fresh
preview before confirming removal. The removal receipt binds the confirming
planner thread and reason. The audit records the project ID, confirmation
digest and reason. These commands use project IDs from `projects.get`.

Projects writes use the board's revision and publication fence. A request that
already holds returns `changed: false` and leaves any earlier audit as recorded.
The audit lists the affected fields and re-added origins for an update, and the
destination for a move. It omits local paths, command text and native route data.

`nucleus release REF --version N --hold-id ID --reason TEXT --relayed QUOTE` releases
an operator-owned merge hold matching the task version and `mergeHold.id` from
`next`, leaving any standard task hold, planner-owned merge hold, review, merge
and Dispatch gates untouched. `amend REF --hold-version N --hold-id ID
--reason TEXT --relayed QUOTE [--brief-version V]` amends the brief from stdin to remove or
replace that operator-owned merge hold through the same brief validation and PR
head checks, keeping operator ownership on a replacement hold. `--version` is the
deprecated alias of `amend`'s `--hold-version`; `release` keeps `--version` (it has
no brief-version guard to collide with).

`planner.actions` lists the newest 100 records. See the
[planner action](../../../engine/crates/nucleus-service/src/planner_action.rs),
its [routes](../../../engine/crates/nucleus-service/src/web/planner_actions.rs)
and the [stored record](../../../engine/crates/nucleus-store/src/planner_actions.rs).

### Local web board

The engine serves the board and Settings on its own loopback listener. Use
`nucleus ui` to issue a short-lived, single-use pairing grant for the current
authority. The browser removes the link fragment, exchanges
the grant and uses an HttpOnly, SameSite=Strict cookie. A link exchange must succeed before the board loads, even when the browser has an existing session. Refused links and connection failures show recovery via `nucleus ui`; a stalled exchange times out after ten seconds. A paired browser can also pair another device, such as the T3 mobile web view, from Settings → Devices: it shows a short code that is single-use, lasts five minutes and burns after five wrong attempts. Only one code is open at a time, and the engine stores only its digest. Both links and codes must still be valid when consumed, including after waiting for session persistence. The code exchange makes the same Host and Origin checks, and it gives the new device an ordinary session that revocation also clears. The engine stores
only a session digest and its authority and expiry in the owner-only profile.
Active sessions survive an engine restart. At the 64-session limit, a new
pairing first expires stale sessions, then replaces the least recently used one
and ends its event stream. A failure before publishing the session file leaves
existing sessions and streams in force; if publishing an eviction succeeds and
the parent-directory sync fails, the updated session set stays in force, the
evicted stream still closes, and pairing fails without issuing a cookie. Pairings,
daily sliding renewals and revocations sync the session file before replying;
non-renewing authenticated uses update eviction order in memory and coalesce onto
a background non-synced write, so an abrupt exit can lose the order of recent
uses. Revocation clears grants and
sessions and ends their event streams. The listener checks the loopback Host
and any supplied Origin. The board's request header and session are required
for its paired API. Controller credentials stay outside the browser. See
[pairing and request checks](../../../engine/crates/nucleus-service/src/web/board.rs)
and [session persistence](../../../engine/crates/nucleus-service/src/web/board/sessions.rs).

Operators revoke all pairings with `nucleus ui --revoke`. On the operator's
instruction, a verified planner reads `nucleus board.revoke-preview` and runs
`nucleus board.revoke REVISION --reason TEXT`. The controller uses `GET` and
`POST /v1/planner/board/revoke` for those commands. The revision is valid for one
service instance and changes when pairings are issued, exchanged or revoked.
A stale request returns HTTP 409 before revocation. A repeat with the same
revision cannot revoke a device paired after the first request. After a failure
or lost reply, check `nucleus planner.actions` before reading a fresh revision.
The [audit](#planner-actions) stores the revision and reason. Keep credentials
and pairing material out of the reason.

The paired API mounts the same planning handlers as the controller API and
checks the caller's authority. Item card reads (`GET /item-cards`) project
every item state, including promoted and dropped items, with a preview bounded
to 280 UTF-16 code units without loading full bodies, while single-item reads
(`GET /items/{id}`) and full-item list reads (`GET /items`) preserve complete
item records for detail views and controller callers.
The board uses card reads for its planning and Closed lists, and reads an
individual full item when opening or acting on it. Project scope is checked on
both paths; an unscoped item lookup still refuses ambiguous IDs.
The browser subscribes to engine invalidations and
re-reads affected data. List refreshes reuse finished cards until the task version,
journal sequence or board timestamp changes. Prerequisites use current task
states on every read. Open planning records use periodic reads while the
stream is disconnected. After 45 seconds without a complete stream frame (three
server heartbeat intervals), the browser only reconnects; a missed heartbeat
never starts initial reads by itself. Each opened stream re-reads the session
before the board renders or refreshes, so a missed first frame never leaves the
pairing unconfirmed; the subscription's opening refresh frame adds no second
read, and later refresh frames re-read it again. Reconnection resynchronizes
open views and stops those periodic reads. A 401 (expired) or 403 (refused,
such as a planner pairing whose enrollment the engine refuses) from the stream
or the session read is permanent: the board stops retrying and asks for a fresh
pairing. Other session read failures retry. A browser view,
Settings read or ordinary planning read consumes the store and cached host
facts. Lifecycle preflight has one conditional read exception when `next`
opens: for a planner needing merge-hold standing, it resolves the responsible
planner, which may exact-read the origin thread from the host when that
thread is absent from the held shell. Ordinary `done` is offered from local
checks and verifies forge evidence only when submitted. See
[orchestration](orchestration.md#shared-task-reads).
Opening a view does not refresh native threads. The typed browser adapter keeps
shared views behind the Rust boundary. A failed or malformed project plan read
shows an error and retry on that project while healthy projects remain usable.
A failed refresh keeps the last readable version, marked possibly out of date,
with Retry while `Edit plan`, `Reopen`, `Mark done` and `Save` wait for a fresh
read and keep any open draft. That retained version is scoped per project and
pairing and is dropped on expired authorization, an archived or removed project,
or a new pairing. A successful refresh clears the error; each project publishes
independently as its read settles, and older reads cannot replace newer results
or diagnostics. A stalled project plan read does not hold later Planning pushes
or another project’s save and editing controls. Pending saves are scoped to
their project; committed writes win over reads started before them. A board plan save sends the version its draft was based on; on a conflict the board keeps the draft and offers Reapply or Reload. A committed
board `plan.set` acknowledges the PUT revision and canonical order without
waiting for registry or session verification; cache publication checks the same
pairing and project access and leaves failed publication to a later refresh,
keeping known finished lanes out of active columns and retaining any newer
observed revision without changing the acknowledged revision. A failed later
refresh keeps that acknowledged version and never retries the write; an
overlapping older read cannot replace it, while a newer read can. Planning
`History` reads each saved version as stored through `plan.get`. `Find lanes`
searches within the header's project selection or the labelled all-projects
scope, keeping the originating plan context when opening a result and keeping
loading, failed and stale reads distinct from an empty result without clearing
the selection or presenting a first page as a total. Task counts on roadmap
cards, in the plan editor and on the lane page (including `Mark done`'s
live-task line) come from the engine task list and show loading or unavailable
state rather than zeros when unread or failed.
Authentication failures retain the board's global handling. See the [paired planning handlers](../../../engine/crates/nucleus-service/src/web/planning.rs),
[board adapter](../../../client/web/rust-adapter.ts) and
[live board transport](../../../client/web/rust-board.ts). See the
[engine board guide](../../../engine/README.md#board) and
[shipped board Settings and reconnect proof](../../../test/rust-task-board.test.ts).

GitHub Accounts is an operator-only settings domain. It stores GitHub host,
user ID, login and the role selections. Each saved account's grant stays in
the local keychain for that engine profile. An unset role uses installed
`gh`. A selected reviewer with an inaccessible or expired grant needs
attention before a review can publish. The existing operator forge credential
still owns PR reads and merges.

Sign-in uses the public [Nucleus Agents GitHub App](https://github.com/apps/nucleus-agents)
with client ID `Iv23liRsqJ59EsNDdtiu`. Device-issued grants refresh with that
public ID. Repository access is limited to the permissions shared by the
app installation and the signed-in user. Phase 1 applies account selection to
formal reviews. The worker account stays inactive until the per-role
credential handoff is verified. See [Spec 070](../specs/070-small-engine.md#rulings)
and [GitHub's device-flow and access rules](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-a-user-access-token-for-a-github-app#using-the-device-flow-to-generate-a-user-access-token).

## Process and data ownership

One process owns each Rust profile and opens its store before publishing the
listener. `ensure` verifies an existing process or starts the configured
release in its own session (`setsid`) from `/` while stripping caller agent and
host session environment variables (preserving the profile's configured host
credential) so those session markers and working directory do not leak into the
detached engine. T3's ACP presence keeps the service alive. Running ACP clients
with an `--ensure-launcher` monitor the engine listener even while idle between
turns and invoke the launcher's `ensure` path after the refusal grace period so
an unannounced exit does not leave the engine down until a new client starts.
When the last connection remains absent through the grace period, the service
reaches a durable safe point and releases its profile lock. A reconnect during
that period cancels shutdown. Startup resumes from recorded state and current
observations. See
[engine startup](../../../engine/crates/nucleus-cli/src/ensure.rs),
[ACP recovery](../../../engine/crates/nucleus-acp/src/recovery.rs) and
[ACP lifecycle](../../../engine/crates/nucleus-service/src/acp.rs).

The daemon supervises the scheduler and host watcher alongside HTTP serving.
An unexpected return or panic from either task ends serving, cancels and joins
the sibling task, and logs the failed task before the process exits with an
error. SIGTERM, SIGINT and SIGHUP close the listener and cancel both tasks.
After one second, the engine logs the work still running, including named
filesystem and blocking housekeeping calls. The engine has five seconds in
total to stop, including runtime teardown. A clean exit is recorded after
teardown. At the deadline, the watchdog sends SIGKILL to the engine and the
supervisor records `signal 9 (KILL)`. The profile stays locked through shutdown.
On startup, the engine logs that the previous run `ended unannounced` with that
cause and reconciles interrupted work from durable state and current observations.

Shutdown cancels a running Effigy dead-stack sweep and kills its
process group. The engine and its supervisor hold the startup lock
(`serve.lock`) until they exit. No other child process inherits it.

The engine owns its durable database, settings, backups and credentials.
Storage defaults to the internal drive, where activated releases run from
`<engine-home>/releases/<sha>/`. Worktrees, scratch and staged builds may use
operator-configured roots or Barge resource classes. Engine and ACP startup
verify the required worktree and scratch placements. Activation and rollback
verify the builds placement when they need to copy a staged release. An
unavailable required volume blocks access to that placement. Additive volume
metadata and unrelated RAM records do not affect placement lookup. Keep the
registered project checkout and its Git common directory in project custody.
The [release contract](release.md) owns roll and rollback.
[Spec 070 rulings 19 and 99](../specs/070-small-engine.md#rulings) and
[storage configuration](../../../engine/crates/nucleus-store/src/settings.rs)
own root selection.

The historical TypeScript database remains an offline read-only backup. The
Rust profile is the active data authority. Existing decisions and past outcomes
remain evidence. See the [migration decisions](../specs/070-small-engine.md#rulings)
and the [pre-cutover service contract](https://github.com/inflatable-cookie/nucleus/blob/737246d22bcb7590e5819da41449d28131ed1b3d/docs/knowledge/contracts/service-boundary.md).

## Responsiveness

The scheduler advances its active and archive scan cursors only after reading
both pages. A failed read leaves both pages eligible for the next pass. The
active scan pages through actionable task states and outstanding prerequisite
records in admission order, so its read cost stays flat as settled history grows.

Read and render from local state. Apart from the conditional `next`
preflight above, the scheduler owns bounded calls to T3 and GitHub. Per
host, it shares a held shell and cached observations across tasks,
reads a precise thread only for a due decision or safety fence, and keeps an
unavailable host on its next due time. A request that times out or returns
incomplete evidence remains unknown. Rechecking it respects the same host
budget. A native title, visibility change or notice needs a recorded reason to
write. Use typed state and push invalidations for the board. See the
[scheduler pass](../../../engine/crates/nucleus-service/src/pass.rs),
[T3 observations](../../../engine/crates/nucleus-hosts/src/thread_snapshots.rs)
and [Spec 070 ruling 11](../specs/070-small-engine.md#rulings).

The 45-second task check still evaluates due work. For a sent role, it reuses
the bounded projection while the shell row holds when the projection names the
assignment's exact native run or the held thread shows no activity. After two
minutes, the next due check refreshes that evidence even if the shell missed a
change. Shell changes, reconnects and
native commands targeting the thread invalidate the held evidence. Observers
already waiting for the same thread can use the completed read. Ordered reads
still take fresh evidence for send, stop, archive and workspace custody.

The T3 health response counts actual thread reads under `threadReadReasons`.
`sentRunEvidence` covers cold, changed or unconfirmed role state.
`sentRunBackstop` covers expired role evidence. `observation` covers retained
roles, planner authority and parent decisions using the held shell.
`orderedEvidence` covers exact reads for pending effects and safety fences.
`inboxEvidence` covers Inbox reconciliation when its projection needs updating.

Native task titles wait 30 seconds for a transient label to settle, including
on snoozed rows. Phase changes and states needing a person publish immediately.
The Inbox uses the same interval for routine running counts and publishes
pending decisions and dispatch pause changes immediately. A candidate that
reverts to the current title is discarded. Visibility and scheduler decisions
use current state throughout.

Measure the change in maintenance-free ten-minute windows on signed builds
after the provider-limit and review-publication releases. Record native thread
reads by reason, accepted task and Inbox titles, and how many lasted under 60
seconds. Record role sends, reports, launches and visibility writes alongside
them so workload changes remain visible in the comparison.
