# Batch tasks

Use one batch task for a highly repetitive sweep across hundreds or thousands of
items in one repository. Ordinary work keeps one task per item. A batch uses one
brief and a separate manifest, split into bounded waves across at most 32
shards, which limits branches and PRs. See
[Spec 073](https://github.com/inflatable-cookie/nucleus/blob/main/docs/knowledge/specs/073-batch-tasks.md).

## Brief settings

Configure the batch with `queue.batch` in the brief front matter:

```yaml
queue:
  complexity: low
  batch:
    shards: 4
    waveSize: 10
    rotateEveryWaves: 5
    reviewMode: final # or wave
    exceptionSweep: {enabled: true}
```

`shards` is 1–32 (default 1), capped by distinct shard groups. `waveSize` is
1–250 items per wave (default 10). `rotateEveryWaves` rotates child threads
after that many completed waves. `reviewMode` defaults to `final` (review each
shard PR once) and can be `wave` (review each wave before continuing).
`exceptionSweep` defaults to enabled and may set `complexity` and
`profileRequest`. A `queue.batch` brief requires a manifest; a manifest without
`queue.batch` uses these defaults. Batch settings and items cannot be amended,
and a batch cannot be report-only or a review entry.

## Admission

`nucleus task.add [PROJECT] --manifest PATH` admits the batch by posting the
stdin brief and the complete manifest JSON together in one request. MCP
`task_add` sends the same `manifest` object inline in one JSON-RPC request. Each
JSON manifest has `version: 1` and a nonempty `items` array. Every item needs a
unique `id` (up to 256 UTF-8 bytes) and JSON `payload` (up to 64 KiB serialized
JSON); optional `shardKey` keeps related items on one shard.

Item count is independent of shard slots and `waveSize` paging, but the full
admission request—brief, task metadata, complete `manifest` and any MCP JSON-RPC
wrapper—must fit within the **24,065,536-byte** HTTP/MCP planning request limit
(`413 Payload Too Large` when exceeded). Keep each `payload` compact
(identifiers or paths rather than large file contents), and split corpora whose
admission payload exceeds 24,065,536 bytes across multiple batch tasks. Once
admitted, workers receive only one bounded `wave.json` slice per wave rather
than the full manifest.

```json
{"version":1,"items":[{"id":"docs/a.md","shardKey":"docs","payload":{"path":"docs/a.md"}}]}
```

## Status and steering

`nucleus next REF` reads aggregate and per-shard status. Steer one shard by the
zero-based index shown in `next`:

- `nucleus answer REF --shard INDEX accept HEAD REASON` or `work TEXT`
- `nucleus move REF PHASE --shard INDEX`
- `nucleus recheck REF --shard INDEX --version VERSION`

The MCP tools `task_answer`, `task_move` and `task_recheck` take the matching
`shard` index.

When enabled (the default), the exception sweep retries failures once. Remaining
failures, or failures with the sweep disabled, raise `BatchExceptions`. Answer
`accept HEAD REASON` to proceed with the exceptions recorded in the final
report, or `work TEXT` for one more finite retry. Set
`queue.batch.exceptionSweep.enabled: false` to skip the sweep; skipped items are
recorded and do not block completion.
