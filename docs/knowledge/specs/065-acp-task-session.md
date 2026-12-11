# 065 — A host-agnostic ACP task session

Status: historical TypeScript implementation. The Rust engine retains the ACP
session design. For the installed `nucleus-rust` provider and its launcher,
see [T3 setup](../../../engine/README.md#set-up-t3).
Owner: Nucleus runtime maintainers
Created: 2026-11-17
Decision: 5e9a3193 (a generic ACP agent in core, parenting per host) and
f590582a (build T3+ACP), Tom 2026-11-17.
Governing refs: [Spec 058](058-responsible-tasks.md) (responsible tasks),
[t3code host adapter](retired/t3code-host-adapter.md) (the host that first needs it),
[service boundary](../contracts/service-boundary.md) (the callback socket and the
catalogue), [orchestration contract](../contracts/orchestration.md) (unknown
delivery, owner verbs).

## Problem

A Nucleus task is hosted in another product's thread. That product shows the
task only as an agent conversation: its lifecycle is invisible, and anything the
operator types reaches a model rather than Nucleus. The T3 code adapter needs a
task thread whose "model" authors nothing — it dispatches the worker and the
reviewer as its own children, so a task is one row in the sidebar with its
lifecycle as the thread's messages.

That thread is not a T3 feature. It is an Agent Client Protocol (ACP) provider
that speaks JSON-RPC over stdio and is a thin client of the running service.

## Design

### 1. The agent: ACP over stdio, no model, no host

`shared/acp/agent.ts` implements exactly the protocol an ACP client drives and
nothing else:

- `initialize` answers `protocolVersion`, `agentCapabilities.loadSession: true`
  (T3 fails every turn without it), `agentInfo` naming `nucleus`, and no auth
  method — a session is authorized by its binding, not by an ACP auth flow;
- `session/new` and `session/load` resolve the thread's working directory to a
  bound session and attach to the service. If no binding exists, `session/new`
  instead opens an inert session advertising the same models; its prompts refuse
  with guidance and never reach the service. `session/load` still refuses. The attach always answers with the
  task's current presentation (`plan`, `tool_call` list, and status-line fallback)
  plus any pending human messages, even when this service already showed that state
  to an earlier agent process for the same session: a relaunched agent rebuilds the
  plan and tool calls from the service without keeping durable state. `session/load`
  replays no message history because Nucleus holds the task's history;
- `session/prompt` holds the turn while the service says to, renders the task's
  activity as native ACP `session/update` `plan`, `tool_call`, and `tool_call_update`
  frames (or, when the client or attach disables structured updates, appends one
  deduplicated status line per real change — `agent_message_chunk` is append-only, so
  a line is never replaced and an unchanged status is never repeated), emits
  human-facing messages (verdict summaries, operator questions named in plain words
  with directions to answer in the Nucleus Inbox, and the finish) as
  `agent_message_chunk`, and
  forwards a person's text from a task session. The inbox never forwards prompt text.
  A client may wrap the person's message in its own instructions, so the
  operator's text is the last `<user_request>` block when the prompt carries one
  and the prompt itself otherwise; a command is matched against that text, never
  against the client's envelope (nucleus#1435).
  An inbox session also raises each service-projected decision as a concurrent
  native form and returns the operator's answer or cancellation receipt. A host that released a turn re-enters the
  thread with a prompt of its own, and the binding's `holdPattern` names it:
  nothing is shown, nothing is forwarded, and the turn is held, which is what
  gives the host's next child a live parent run (nucleus#1305);
- `session/cancel` ends the held turn at once, so the client can steer;
- `session/set_model` accepts the two advertised models.

Two models are advertised (`nucleus` and `nucleus-quiet`) because an ACP client
may require a list and T3 requires at least two. They differ only in their
display name: the agent has no model, so the choice has no effect.

The thread's opening prompt is not forwarded. It establishes the thread itself
(an ACP client prefixes its own instructions), and the operator's later prompts
are the messages. Exactly one prompt holds that slot per session, and any first
prompt takes it — including one the agent does not answer. A host's waking
notification that arrives before the operator's first message therefore cannot
turn that message into an opening prompt and swallow it. Anything the agent must *not* answer arrives as configuration,
never as parsing: the binding may carry an `ignorePattern` and a `holdPattern`
the host adapter supplies, and `NUCLEUS_ACP_IGNORE_PATTERN` /
`NUCLEUS_ACP_HOLD_PATTERN` override them for a host that cannot mint one. A prompt
matching the ignore rule ends the turn silently: nothing is shown and nothing is
forwarded, which is how a host's own waking notification stays out of the task. A
prompt matching the hold rule is the same silence with the turn kept open, which is
how a host re-enters a thread it released so the thread has a live run to parent its
next child. Both are regular-expression sources the host adapter owns; the agent
parses no remote text and knows no host. The two rules stay distinct on purpose: a
notification has nothing left to do, a re-entry exists to keep the run alive.

The agent keeps no durable state. Killing it and relaunching it reattaches from
the binding and the task row.

The Rust provider drains queued replies when stdin closes. If writing to
stdout fails, it stops reading and exits with a nonzero status so T3 can
restart it, even if stdin is still open.

### 2. The binding is minted, never read from text

`shared/acp/binding.ts` owns the shapes, the paths and the pointer read;
`core/acp/binding.ts` owns minting and verification, under `<data home>/acp/`:

- `sessions/<task id>.json` is the authority: `{sessionId, taskId, tokenHash,
  createdAt}`, owner-only. Minting again for the same task replaces it, so every
  earlier token stops working at once.
- `bindings/<sha256(checkout)>.json` is the pointer the agent reads:
  `{sessionId, taskId, socketPath, token, ignorePattern?, holdPattern?}`,
  owner-only, keyed by the canonical path of the checkout the client launches the
  agent in.

Nothing is written into the checkout, so a bound session never appears in
`git status`. The token exists only in the pointer and as a hash in the record:
it is never returned by an RPC, printed by the CLI, or written to a log. A
request is authorized by the record — a wrong token, another task's record, or a
replaced session all refuse as the store's one unauthorized-callback class, so
the socket answers 401 and no refusal distinguishes the cases.

`acp.bind` (`shared/rpc/acp.ts`) is the one catalogue method: it mints the
session for a task that has a checkout and answers with the session id and the
pointer's path. Host adapters call it in-process before they open a task's
thread; an operator calls it from the CLI to register the agent in an
ACP-capable app by hand. A process that serves no ACP sessions refuses it
instead of minting a pointer nothing answers. The catalogue method names only the
task; a host adapter calls `bind` in-process with its own `ignorePattern` and
`holdPattern`, which is how the T3 adapter's parent thread is armed before it is
launched.

### 3. The service API: hold, release, structured activity presentation

`core/acp/sessions.ts` serves three callback routes on the existing callback
socket, authenticated by the minted token:

- `POST /acp-turn` `{taskId, sessionId, waitMs, attach?}` answers
  `{state: "hold" | "release", reason, messages, task, presentation}`. `waitMs` is 0 for an
  attach and up to 25 s for a held turn. The answer is derived from the task
  row, its runs, events, open decisions, and `taskActivity` (Spec 068 §2), never
  cached as a decision:
  - `hold` while the task is unfinished; `presentation` carries the current
    `plan` (`Queued`, `Working`, `Review round N of M`, `Merge`, `Close`), the
    participant, repair and current-wait `toolCalls`, and the fallback
    `statusLine`. `messages` carries only human-facing entries (verdict
    summaries, open operator questions named in plain words, and the finish) when
    they newly appear, and nothing when unchanged (a version bump, a poll, a
    re-entry);
  - an attach (`attach: true`) always carries the full current `presentation`
    and any current open question or finish message, whatever this service already
    showed for that session, so a relaunched agent rebuilds the plan and tool
    calls from scratch;
  - `release` when the task is terminal, or when a host adapter called
    `release(sessionId, reason)`. A release directive is consumed by the turn
    that acts on it and the next turn holds again, which is what "release the
    parent between children, re-enter by message" needs. Directives are
    memory-only, so a service restart re-derives the answer from the task.
    A task turn carries no `elicitations`: operator decisions belong to the host
    Inbox (Spec 032), so no decision holds a task thread.
- `POST /acp-turn` `{kind: "inbox", hostId, sessionId, waitMs, attach?}` answers
  `{kind: "inbox", hostId, state, reason, messages, elicitations}`. It holds while
  a decision this Inbox owns is offered, and `elicitations` names the offerable
  versions whose cards the host has confirmed absent. An attach raises no card.
- `POST /acp-answer` authenticates a task or host-scoped inbox session, checks the
  offered decision and version, and records an operator answer or the operator's own
  dismissal receipt. A cancellation a host makes for a card whose turn ended is not
  the operator's and records nothing (see [T3 decisions](retired/t3code-host-adapter.md#operator-decisions-on-t3)).
- `POST /acp-message` `{taskId, sessionId, eventId, text}` records the
  operator's text through the existing message route and answers its receipt.

`core/acp/lifecycle.ts` owns the presentation derived from `taskActivity`:
- **Plan**: five entries (`Queued`, `Working`, `Review round N of M`, `Merge`,
  `Close`), each `pending`, `in_progress`, or `completed`, updated in place as
  the task moves.
- **Tool calls**: one `tool_call` per participant run with a plain title (such
  as `"Worker: implementing the brief"` or `"Reviewer: reviewing PR #430 at c86dc5a"`)
  and one per automatic repair titled with its cause and attempt (such as
  `"Reviewer thread vanished · starting a fresh reviewer (1 of 3)"`).
  `tool_call_update` keeps status (`in_progress` / `completed` / `failed`) and a
  short detail line current from `activity.detail` (running tool and elapsed
  time, permission prompt, or between-steps wait).
  A repair attempt keeps one call id from the moment its episode is reserved,
  through its run's launch and its settlement, and takes its title from the
  launch the attempt itself recorded (`telemetry_recovery`'s episode id, target
  role, cause and action) — so a later repair never relabels an earlier one.
  The identity is attempt-scoped (`repair:<episode>:<n>`). Attempts are numbered in
  journal order under their episode: each coordinator launch (`telemetry_recovery`)
  and each reservation that ended before a run was bound (`recovery_attempt_settled`)
  is the next attempt, and both events name the episode and the index. A retry under
  the same episode is therefore a new call and never reuses a settled attempt's id.
  A launch recorded before launches named their episode is keyed by its run id
  (`repair:<run>`) and keeps its own cause, target role and charge rule: an outage
  launch is not charged.
  Settlement is one fact per attempt, and a call's terminal status comes only from
  the fact for that exact attempt. A bound attempt settles with its own run row: its
  authenticated report, release or supersession. A reserved attempt (a live episode
  with no run bound) settles with exactly one `recovery_attempt_settled` event naming
  its episode, index and outcome: escalated, resolved, cleared for an admission or
  capacity wait, cleared by another write (an owner restart, say), or superseded by a
  newer episode. The task store writes it in the same transaction as whichever task
  write ends the reservation, so no path can end one without it. An escalation fails
  the call and every other outcome completes it. A fact about an earlier attempt
  under the same episode never settles or hides a later one. A run's authenticated
  report completes its attempt while the episode is still settling, and that one
  call keeps its single status throughout report and settlement; the agent also
  never moves a settled attempt back to in progress. The displayed attempt is derived from the settled
  charge facts: a launch no provider outage charged, and a launch a proved pre-send
  host-read refusal released and refunded (`recovery_transient_read_released`), stay
  outside the count, so the ordinal and the fixed per-cause limit never grow on their
  account.
  Whenever no run or repair is in progress, the current reading is its own
  `activity` call, so a review gap or a person-owned wait with no live run still
  shows in the structured view instead of leaving only a plan step in progress.
  Each wait occurrence has its own call lifetime, keyed by the fact the activity
  derivation selected for the reading (`activity.occurrence`: the open decision, the
  recorded stop, the host wait, the permission, a launch in flight, a deferred read of
  the coordinator's host (its run and last good observation), the repair episode,
  or the last concluded run and phase when no single fact owns it). A wait keeps one id
  for its whole duration, so a secondary stop recorded beside a continuing host wait
  never splits it, and a fresh occurrence — a second decision, a new stop, another
  concluded run — is a new call. The reading's own `since` is never the key: several
  readings default it to the task's last write, which is not an occurrence.
  The agent also gives every observed lifetime its own wire id: a waiting occurrence
  whose call ended and whose reading then returned (a board dispatch hold released and
  set again, which updates no task fact) opens a new call instead of setting the
  settled one back to in progress. A repair attempt is different: its call is keyed by
  the attempt and lives from its reservation through its bind to its own settlement. It
  is never completed because one presentation happened to leave it out (an operator
  decision in front of the reading, say), and it never reopens under a new id — a stale
  live snapshot of an already-settled attempt is dropped. A recovering reading with no
  attempt in progress (an uncertain launch being checked) is shown as a wait call, never
  as an invented attempt. Settled history stays quiet: a
  finished participant run or a settled repair attempt is in every later presentation
  and keeps its one call, so an unchanged poll never adds a copy. That bookkeeping is
  in-memory per process, so a relaunched agent still rebuilds the whole current view
  from the service.
- **Messages**: kept strictly for what a person reads — a verdict's summary, an
  operator question, and the finish — with no raw IDs, SHAs, host identifiers
  (`mcp:…`, `thread:…`, `t3code:…`) or stop codes. A question names its decision in
  plain words (its headline) and tells the operator to answer it in the Nucleus Inbox,
  where the decision's card is offered and answered. It carries no custom-scheme link
  and no address of its own: no ACP client resolves a custom scheme (planner ruling,
  2026-11-23, round 3).
- **Fallback**: `presentation.statusLine` supplies one concise status line when
  a client or attach opts out of structured updates (`clientCapabilities` or
  attach params disabling `structuredUpdates`/`plan`/`toolCalls`, or
  `NUCLEUS_ACP_TEXT_FALLBACK=1`). `agent_message_chunk` is append-only, so the
  fallback appends exactly one line per real status change and never a line on a
  tick that changed nothing (an unchanged reading is compared against the last
  line shown). The agent never composes task text of its own.

The agent writes each message line as its own paragraph (`text` plus a blank line),
because clients join message chunks without a separator. It also skips a line
identical to the one a session showed last, so a repeated attach cannot repeat it.
The hold rule for a host's re-entry is an exact match. On the installed nightly
(`0.1.11-nightly.20261119.4928`) a `system`-created re-entry holds the run too, but T3
shows it as a user bubble, so there is no quiet re-entry to use. Current parents hold the
plain sentence the adapter sends (`Nucleus keeps this task thread open for its
next role.`). For a legacy T3 binding naming the old marker, the agent also
holds that exact sentence, so re-entry never exposes the marker or task ID.

### 4. The operator's text is an operator message

`AgentMessages.operatorMessage` records the text as a message from the operator
about its own task — the one sender with no agent behind it (`fromRole:
"operator"`) — and delivers it through the existing message machinery to
whoever is doing the work: the worker when the task has one, else the reviewer,
else the planner ladder. It is information only, like every message: no
authority, no brief change, no hold change, and the recorded duplicate and rate
rules apply. The agent never answers operator text itself, and a failed forward
ends the turn with the reason rather than resending.

## Failure behaviour

- The service unreachable at `session/new`/`session/load` waits on the same
  bounded backoff as a held turn: six attach calls, about thirty seconds, so a
  session open that meets a socket gap does not fail the provider's first turn. Then
  it refuses with the reason: no session id is invented. A refused credential refuses
  at once.
- In the Rust provider, an attachment and its retries leave stdio available for
  other sessions, including cancellation of a held turn. Requests that depend on
  the pending attachment are handled in input order after it resolves. The
  provider bounds both in-flight attachments and queued requests, and refuses
  excess requests with their original IDs.
- The service unreachable mid-turn (a Nucleus roll, or a callback socket being
  replaced) does not end a held turn. The same session keeps polling after a
  bounded, doubling wait (one second, capped at thirty), with no re-minted
  binding and no manual restart, so the turn resumes once the socket answers.
  After three consecutive failures it shows one fault line for the outage:
  "Nucleus is unreachable (…); this turn stays open and resumes when Nucleus
  answers." Only a release, `session/cancel` or a closed stdin ends the turn.
  A `session/cancel` during a backoff ends it at once.
- A refused credential (the callback socket answers 401) is permanent, so it is
  the one transport failure that ends the turn, with one line naming the refusal.
- A prompt while a turn is in flight is refused (`-32602`); the client cancels
  and sends the person's text as a new prompt, which is exactly how an ACP
  client steers.
- A closed stdin ends every held turn and abandons pending attachments. The Rust
  provider drains queued output on stdin EOF and drops all session work if stdout
  fails.
- The agent never retries a message: unknown delivery is not permission.
- A process that serves no ACP sessions refuses the routes rather than
  answering an empty turn.

## Verification

`test/acp-agent.test.ts` drives the agent over stdio with recorded ACP traffic:
initialize, new, load (and a mismatched load), a held prompt with the lifecycle
line and its release, an operator prompt forwarded, an ignored wake prompt (also
when it is the session's first prompt, so the operator's next message is still
forwarded), an empty first prompt, cancel and the following steer, a prompt
refused while in flight, a service unreachable mid-turn (one fault line, the same
session resumed, a card raised once across the outage, cancel during a backoff), a
refused credential ending the turn, the real socket's 401 status on the wire, a
service unreachable at session/new, the refusal codes, a closed stdin, and the launched entry point's
missing-binding answer.

The archived TypeScript agent used a socket client and an environment-based
entrypoint.
See [Spec 070](070-small-engine.md) for the installed Rust provider and its
startup contract.

The agent tests also cover the hold rule: a re-entry prompt shows nothing, forwards
nothing, holds the turn until the service releases it, and leaves the operator's
next message still forwarded; an ignore rule ends the turn while a hold rule holds
it. The inbox `ui` tests also drive the nightly harness's own envelope — the
client's instructions plus a `<user_request>` block — proving the operator's `ui`
inside it opens the board, a tool-originated message there does not, and a failed
open still answers with its actionable line (nucleus#1435).
The service tests prove a mint carries both host rules into the binding and
that a mint without them writes neither.

The installed ACP provider's protocol tests in
`engine/crates/nucleus-cli/tests/acp_protocol.rs` cover concurrent inbox forms,
unbound sessions, reattachment after closeout, parent turn holds, and recovery
after a missed report wake.

Affected unit files cover the rest; `effigy check` and `effigy qa:docs` gate the
docs.

## T3 inbox and decision forms

A T3 inbox is a second binding kind scoped to a host, with its own owner-only
credential and dedicated directory. It has no task identity and cannot invoke the
task message route. The service projects operator decisions into native ACP
forms; the agent holds several requests at once and sends accepted answers or
cancel receipts back over the authenticated callback. The service checks the
decision version and the session's scope before recording an operator answer.
Task bindings continue to use their checkout and task identity.

A card belongs to the turn that raised it. The agent remembers a raised card for
that turn only, so one version has at most one live card and the next held turn
raises again whatever the service still offers; the offer itself is the service's
decision, and it names only the versions the host confirmed absent in its own read
of pending requests (`observedCards`). An unobserved scope offers no versions.
An answer the service could not record is never resent:
the version stays open and is offered again, and the operator's next answer is a
fresh delivery. A cancel is recorded as the operator's dismissal only when it
arrives for a card the held turn raised; a card a client settles after its turn
ended is a settlement and records nothing. T3-specific thread creation, card
settlement and restart behavior belong to the
[T3 adapter](retired/t3code-host-adapter.md#operator-decisions-on-t3).

In the Rust engine, the Inbox subscribes to service invalidations while a turn
is held. A form identifies one ordinary decision from the planning store.
The authenticated Inbox callback records its operator answer against the
pending record. For a task question, that record also carries the task row
version, and the scheduler checks the exact merged head before using the
answer. The scheduler observes and settles native requests and re-enters an
idle Inbox when decisions are pending.

The confirmation for a typed command is a receipt held in memory for its native
run. Reading it keeps it, so a client that lost the response reads the same one
again. The client shows it once and acknowledges its id, which removes it.

## Not in this spec

Parenting role threads as ACP children of this session, and registering the
Nucleus provider in T3, are the host adapter's work
([t3code host adapter](retired/t3code-host-adapter.md), "Native parenting"): it holds the
turn while a child is active, releases it when no child is, and re-enters with a
`holdPattern` prompt before the next child. Registering the provider
used one operator setting (`nucleus-acp` was the TypeScript launcher); a drift
in the client's ACP revision is the adapter's compatibility check, not the
agent's.
