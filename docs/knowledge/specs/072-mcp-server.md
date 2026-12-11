# Spec 072 — External MCP server for planning and task control

Status: approved
Audience: external MCP client implementers and Nucleus service maintainers

[Spec 070](070-small-engine.md) governs the Rust engine's lifecycle and
authority. The [service boundary](../contracts/service-boundary.md) owns the
local HTTP boundary. This spec defines the MCP surface exposed through it.

## Goal and scope

External clients that support MCP but have no local filesystem access can
discover Nucleus projects and manage their plans, items and tasks. Gemini
desktop is the first HTTP client. Both transports expose one MCP tool catalog
and use the same authentication, actor identity and command permissions.

The service remains the authority for planning records, task state and side
effects. MCP access does not grant general controller or operator authority.

## Transports and request boundary

The Rust service exposes Streamable HTTP at `/mcp`, bound only to its loopback
listener. This transport is first so Gemini desktop can connect. It follows the
existing local HTTP checks: accept one `Host` naming the configured loopback
address or `localhost` on the listener's port; allow no `Origin`, or one exact
`http://` origin matching that `Host`; reject duplicate or mismatched headers.
It does not enable a network-facing bind or broaden the local HTTP boundary.

The `nucleus mcp` stdio subcommand forwards MCP messages to the same server
handlers and policy. It is an alternate transport, not a separate command
surface. The bridge forwards JSON-RPC responses and reports other HTTP responses
with their status and cause; read an uncertain outcome before retrying a write.
Both transports require a dedicated MCP client token; board sessions,
controller credentials and run tickets are not MCP credentials.

## Named client tokens

An operator creates a named client token with `nucleus mcp.token.*` or Board
Settings. Creation returns the plaintext token once. Nucleus stores only its
SHA-256 digest and verifies presented tokens in constant time. Active token
names are unique; a revoked name may be reused.

The CLI and Board Settings support create, list and revoke. Listing returns only
`id`, `name`, `createdAtMs`, `lastUsedAtMs` and `revokedAtMs`; it never returns
the token or digest. A successful authenticated use updates `lastUsedAtMs`.
Revocation takes effect immediately. A revoked or unknown token is rejected;
HTTP responds with 401.

The operator API uses `GET` and `POST /v1/settings/mcp-tokens` and
`POST /v1/settings/mcp-tokens/{id}/revoke`. Creation accepts `{ "name": "…" }`;
its response includes `token` once alongside camel-case metadata. Names are
trimmed before storage. The CLI commands are `mcp.token.create NAME`,
`mcp.token.list` and `mcp.token.revoke ID_OR_NAME`. These settings endpoints
require operator authority and never accept MCP client tokens. Authenticated planners
receive 403 with a reason when they access them.

## Actor identity and authority

Each authenticated client acts as the distinct named actor
`mcp-client:<id>:<name>`. The `mcp:` prefix is reserved for T3 Code thread IDs,
including `mcp:launch:...` and `mcp:<uuid>`. Nucleus records the MCP client
identity in the origin of tasks admitted through MCP and in audit trails for MCP
writes. This identifies the client token that made each change, separately from
T3 threads and local controllers.

The MCP surface grants the following operations:

| Area | Allowed operations |
| --- | --- |
| Discovery and reads | Active projects and repositories; plans; lanes and runway progress; leads and papercuts; decisions; tasks and task detail; `next`; `history`; attention and Inbox summaries. |
| Planning and item writes | `plan.set`, `lane.put`, `lane.status`, `item.add`, `item.edit`, `item.park`, `item.drop`, `item.reopen`, `item.promote`, `decision.add`. |
| Lane wakeups | Read lane wakeups from `attention_list` (`laneWakeups`). A wake settles when the planner acts on its lane; there is no acknowledgement tool. |
| Lane runways | Read and revise runways, mark the current phase done, pause, and tag a task with its lane at admission. See [Spec 076](076-lane-runways.md#surfaces). |
| Milestones | Read, create, change open membership, cancel and record an operator-confirmed release outcome. See [Spec 075](075-milestones.md#surfaces). |
| Task control | `task.add`, `move`, `answer`, `amend`, `hold`, `release`, `cancel`, `promote`, `demote`, `recheck`, `done`, `set-dependencies`. |

The surface excludes Settings mutations for Dispatch, Profiles, Hosts and
Storage; project administration, archive, restore and removal; `board.revoke`;
operator-only Inbox answers; and operator merge-hold overrides. In particular,
`decision.add` can raise a decision but does not authorize answering an
operator-only decision. Task hold and release remain ordinary task controls;
they cannot override an operator-owned merge hold.

`task_history` returns up to 200 events per page. For `item_edit`, omitting
`lanes` preserves the current attachments; an empty array removes them.

## MCP-originated tasks and notices

Admitting a task through MCP does not require a T3 thread or local filesystem
access on the MCP client. The client selects an active project and a registered
repository using Nucleus records; it does not supply or prove a local checkout.

Questions, waits and completion outcomes remain queryable through
`attention_list`, `task_next` and `tasks_list`. Proactive notices for an
MCP-originated task route to the project's claimed T3 planner, with the Board
Inbox used where applicable. MCP reads remain available to clients that do not
have a T3 connection.

## Delivery cuts

1. This specification establishes the design and authority boundary.
2. Add durable named-token storage, lifecycle commands and authentication.
3. Add the shared MCP server and loopback Streamable HTTP endpoint.
4. Add token management in Board Settings and the `nucleus mcp` stdio
   transport.

## Acceptance oracle

- HTTP MCP is reachable only through the loopback listener and applies the
  existing Host and Origin rules. Invalid or revoked tokens receive HTTP 401.
- The CLI and Board Settings support token creation, metadata-only listing and
  revocation. Creation reveals plaintext once; active names are unique;
  revocation is immediate.
- Both transports expose the same tool surface and enforce the same token
  authentication, actor attribution and operation allowlist.
- MCP-originated tasks and write audits identify the named MCP actor. Excluded
  operator and Settings operations remain unavailable even when the client is
  authenticated.
- A client without a T3 thread or local checkout can admit a task for a
  registered repository and query its attention, next action and outcome.
