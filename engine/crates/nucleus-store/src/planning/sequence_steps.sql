CREATE TABLE lane_steps (
  id TEXT NOT NULL, project_id TEXT NOT NULL, lane_key TEXT NOT NULL, revision INTEGER NOT NULL,
  position INTEGER NOT NULL CHECK(position >= 0), type TEXT NOT NULL CHECK(type IN ('stage','checkpoint')),
  kind TEXT, title TEXT NOT NULL CHECK(length(trim(title)) > 0), instructions TEXT NOT NULL,
  status TEXT NOT NULL CHECK(status IN ('pending','active','halted','done','reached')),
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  targets TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(targets) AND json_type(targets)='array'),
  PRIMARY KEY(id, revision), UNIQUE(project_id, lane_key, revision, position),
  UNIQUE(project_id, lane_key, revision, id),
  FOREIGN KEY(project_id, lane_key, revision) REFERENCES lane_sequence_revisions(project_id, lane_key, revision),
  CHECK((kind IS 'peer_work') = (json_array_length(targets) > 0)),
  CHECK((type='stage' AND kind IS NULL) OR (type='checkpoint' AND kind IS NOT NULL AND kind IN ('operator_review','ui_check','decision','replan','peer_work')))
) STRICT;
