CREATE TABLE batch_executions (
  execution_id TEXT PRIMARY KEY REFERENCES tasks(id),
  task_id TEXT NOT NULL,
  shard_index INTEGER NOT NULL,
  resume_wave INTEGER NOT NULL DEFAULT 0 CHECK (resume_wave IN (0, 1)),
  UNIQUE (task_id, shard_index),
  FOREIGN KEY (task_id, shard_index) REFERENCES batch_shards(task_id, shard_index)
) STRICT;

CREATE TABLE batch_wave_receipts (
  execution_id TEXT NOT NULL REFERENCES batch_executions(execution_id),
  instance TEXT NOT NULL,
  run TEXT NOT NULL CHECK (json_valid(run)),
  PRIMARY KEY (execution_id, instance)
) STRICT;

CREATE INDEX batch_items_wave ON batch_items(task_id, shard_index, wave_number, ordinal);
