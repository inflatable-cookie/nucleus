CREATE TABLE batch_configs (
  task_id TEXT PRIMARY KEY REFERENCES tasks(id),
  shard_count INTEGER NOT NULL CHECK (shard_count > 0),
  wave_size INTEGER NOT NULL CHECK (wave_size > 0),
  rotate_every_waves INTEGER CHECK (rotate_every_waves IS NULL OR rotate_every_waves > 0),
  review_mode TEXT NOT NULL CHECK (review_mode IN ('final', 'wave')),
  exception_sweep TEXT NOT NULL CHECK (json_valid(exception_sweep)),
  manifest_digest BLOB NOT NULL CHECK (length(manifest_digest) = 32),
  total_items INTEGER NOT NULL CHECK (total_items > 0)
) STRICT;

CREATE TABLE batch_shards (
  task_id TEXT NOT NULL REFERENCES tasks(id),
  shard_index INTEGER NOT NULL CHECK (shard_index >= 0),
  phase TEXT NOT NULL CHECK (phase IN (
    'queued', 'working', 'wave_reviewing', 'wave_changes',
    'pr_publishing', 'pr_reviewing', 'merging', 'closing',
    'done', 'cancelled', 'blocked', 'error'
  )),
  worktree_path TEXT,
  branch TEXT NOT NULL,
  base_head TEXT,
  head TEXT,
  reviewed_head TEXT,
  reviewed_wave INTEGER NOT NULL DEFAULT 0 CHECK (reviewed_wave >= 0),
  current_wave INTEGER NOT NULL DEFAULT 0 CHECK (current_wave >= 0),
  waves_since_rotation INTEGER NOT NULL DEFAULT 0 CHECK (waves_since_rotation >= 0),
  sweep_started INTEGER NOT NULL DEFAULT 0 CHECK (sweep_started IN (0, 1)),
  threads TEXT NOT NULL CHECK (json_valid(threads)),
  run TEXT CHECK (json_valid(run)),
  pr TEXT CHECK (json_valid(pr)),
  verdict TEXT CHECK (json_valid(verdict)),
  attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 3),
  question TEXT CHECK (json_valid(question)),
  work_continuation TEXT CHECK (json_valid(work_continuation)),
  version INTEGER NOT NULL DEFAULT 1 CHECK (version > 0),
  PRIMARY KEY (task_id, shard_index)
) STRICT;

CREATE TABLE batch_items (
  task_id TEXT NOT NULL,
  shard_index INTEGER NOT NULL,
  ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
  item_id TEXT NOT NULL,
  shard_key TEXT,
  payload TEXT NOT NULL CHECK (json_valid(payload)),
  state TEXT NOT NULL CHECK (state IN (
    'pending', 'leased', 'done', 'approved', 'failed', 'skipped'
  )),
  sweep_eligible INTEGER NOT NULL DEFAULT 0 CHECK (sweep_eligible IN (0, 1)),
  wave_number INTEGER CHECK (wave_number IS NULL OR wave_number > 0),
  commit_sha TEXT,
  note TEXT,
  attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
  updated_at_ms INTEGER NOT NULL,
  PRIMARY KEY (task_id, item_id),
  FOREIGN KEY (task_id, shard_index) REFERENCES batch_shards(task_id, shard_index)
) STRICT;

CREATE INDEX batch_items_shard_state
  ON batch_items (task_id, shard_index, state, ordinal);
