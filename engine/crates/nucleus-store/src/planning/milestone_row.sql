CREATE TABLE IF NOT EXISTS milestones (
  project_id TEXT NOT NULL,
  id TEXT NOT NULL,
  revision INTEGER NOT NULL CHECK(revision > 0),
  title TEXT NOT NULL CHECK(length(trim(title)) > 0),
  scope TEXT NOT NULL,
  target_kind TEXT NOT NULL CHECK(target_kind IN ('milestone_qa', 'release')),
  report_lane_key TEXT NOT NULL CHECK(length(trim(report_lane_key)) > 0),
  status TEXT NOT NULL CHECK(status IN ('open', 'qa', 'ready', 'settled', 'cancelled')),
  qa_task_id TEXT REFERENCES tasks(id),
  create_request_id TEXT,
  create_request_digest TEXT,
  create_actor TEXT,
  outcome TEXT CHECK(outcome IS NULL OR outcome IN ('passed', 'release_approved', 'held', 'cancelled')),
  actor TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  settled_at INTEGER,
  PRIMARY KEY (project_id, id),
  FOREIGN KEY (project_id, report_lane_key) REFERENCES planning_lanes(project, id),
  CHECK ((status IN ('settled', 'cancelled') AND outcome IS NOT NULL AND settled_at IS NOT NULL)
      OR (status NOT IN ('settled', 'cancelled') AND outcome IS NULL AND settled_at IS NULL)),
  CHECK ((status = 'cancelled' AND outcome = 'cancelled')
      OR (status != 'cancelled' AND (outcome IS NULL OR outcome != 'cancelled')))
) STRICT;
