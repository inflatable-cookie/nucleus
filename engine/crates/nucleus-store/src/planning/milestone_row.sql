CREATE TABLE IF NOT EXISTS milestones (
  project_id TEXT NOT NULL,
  id TEXT NOT NULL,
  revision INTEGER NOT NULL CHECK(revision > 0),
  title TEXT NOT NULL CHECK(length(trim(title)) > 0),
  scope TEXT NOT NULL,
  target_kind TEXT NOT NULL CHECK(target_kind IN ('milestone_qa', 'release', 'checkpoint')),
  report_lane_key TEXT,
  status TEXT NOT NULL CHECK(status IN ('open', 'qa', 'qa_failed', 'check_in', 'settled', 'cancelled')),
  outcome TEXT CHECK(outcome IS NULL OR outcome IN ('passed', 'release_approved', 'checked', 'held', 'cancelled')),
  actor TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  settled_at INTEGER,
  barrier_after INTEGER,
  PRIMARY KEY (project_id, id),
  FOREIGN KEY (project_id, report_lane_key) REFERENCES planning_lanes(project, id),
  CHECK ((target_kind = 'checkpoint' AND report_lane_key IS NULL)
      OR (target_kind IN ('milestone_qa', 'release') AND report_lane_key IS NOT NULL AND length(trim(report_lane_key)) > 0)),
  CHECK ((status IN ('settled', 'cancelled') AND outcome IS NOT NULL AND settled_at IS NOT NULL)
      OR (status NOT IN ('settled', 'cancelled') AND outcome IS NULL AND settled_at IS NULL)),
  CHECK ((status = 'cancelled' AND outcome = 'cancelled')
      OR (status != 'cancelled' AND (outcome IS NULL OR outcome != 'cancelled')))
) STRICT;
