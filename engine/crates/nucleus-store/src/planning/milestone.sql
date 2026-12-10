CREATE TABLE IF NOT EXISTS milestone_lanes (
  project_id TEXT NOT NULL,
  milestone_id TEXT NOT NULL,
  lane_key TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('active', 'ended')),
  added_revision INTEGER NOT NULL CHECK(added_revision > 0),
  added_by TEXT NOT NULL,
  added_at INTEGER NOT NULL,
  ended_at INTEGER,
  ended_reason TEXT CHECK(ended_reason IS NULL OR ended_reason IN ('removed', 'settled', 'cancelled')),
  ended_by TEXT,
  reason TEXT,
  PRIMARY KEY (project_id, milestone_id, lane_key, added_revision),
  FOREIGN KEY (project_id, milestone_id) REFERENCES milestones(project_id, id),
  FOREIGN KEY (project_id, lane_key) REFERENCES planning_lanes(project, id),
  CHECK ((state = 'active' AND ended_at IS NULL AND ended_reason IS NULL AND ended_by IS NULL AND reason IS NULL)
      OR (state = 'ended' AND ended_at IS NOT NULL AND ended_reason IS NOT NULL AND ended_by IS NOT NULL AND reason IS NOT NULL AND length(trim(reason)) > 0))
) STRICT;

CREATE UNIQUE INDEX IF NOT EXISTS milestone_lanes_one_active ON milestone_lanes (project_id, lane_key)
  WHERE state = 'active';
