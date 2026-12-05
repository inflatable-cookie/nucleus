CREATE TABLE IF NOT EXISTS milestones (
  project_id TEXT NOT NULL,
  id TEXT NOT NULL,
  revision INTEGER NOT NULL CHECK(revision > 0),
  title TEXT NOT NULL CHECK(length(trim(title)) > 0),
  scope TEXT NOT NULL,
  target_kind TEXT NOT NULL CHECK(target_kind IN ('milestone_qa', 'release', 'checkpoint')),
  report_lane_key TEXT,
  status TEXT NOT NULL CHECK(status IN ('draft', 'open', 'qa', 'qa_failed', 'check_in', 'settled', 'cancelled')),
  outcome TEXT CHECK(outcome IS NULL OR outcome IN ('passed', 'release_approved', 'checked', 'held', 'cancelled')),
  actor TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  settled_at INTEGER,
  PRIMARY KEY (project_id, id),
  FOREIGN KEY (project_id, report_lane_key) REFERENCES planning_lanes(project, id),
  CHECK ((target_kind = 'checkpoint' AND report_lane_key IS NULL)
      OR (target_kind IN ('milestone_qa', 'release') AND report_lane_key IS NOT NULL AND length(trim(report_lane_key)) > 0)),
  CHECK ((status IN ('settled', 'cancelled') AND outcome IS NOT NULL AND settled_at IS NOT NULL)
      OR (status NOT IN ('settled', 'cancelled') AND outcome IS NULL AND settled_at IS NULL)),
  CHECK ((status = 'cancelled' AND outcome = 'cancelled')
      OR (status != 'cancelled' AND (outcome IS NULL OR outcome != 'cancelled')))
) STRICT;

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

CREATE TABLE IF NOT EXISTS milestone_write_receipts (
  project_id TEXT NOT NULL,
  receipt_id TEXT NOT NULL CHECK(length(trim(receipt_id)) > 0),
  request_id TEXT CHECK(request_id IS NULL OR length(trim(request_id)) > 0),
  recovery_key TEXT CHECK(recovery_key IS NULL OR length(trim(recovery_key)) > 0),
  operation TEXT NOT NULL CHECK(operation IN ('create', 'edit', 'lane_add', 'lane_remove', 'activate', 'reopen', 'cancel', 'close')),
  milestone_id TEXT NOT NULL,
  expected_revision INTEGER CHECK(expected_revision IS NULL OR expected_revision > 0),
  resulting_revision INTEGER NOT NULL CHECK(resulting_revision > 0),
  request_digest TEXT NOT NULL,
  actor TEXT NOT NULL,
  recorded_at INTEGER NOT NULL,
  response_json TEXT NOT NULL CHECK(json_valid(response_json)),
  PRIMARY KEY (project_id, receipt_id),
  FOREIGN KEY (project_id, milestone_id) REFERENCES milestones(project_id, id)
) STRICT;

CREATE UNIQUE INDEX IF NOT EXISTS milestone_write_receipts_request
  ON milestone_write_receipts (project_id, request_id)
  WHERE request_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS milestone_write_receipts_recovery
  ON milestone_write_receipts (project_id, recovery_key)
  WHERE recovery_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS milestone_barriers (
  project_id TEXT NOT NULL,
  milestone_id TEXT NOT NULL,
  attempt INTEGER NOT NULL CHECK(attempt > 0),
  state TEXT NOT NULL CHECK(state IN ('running', 'closed', 'retired')),
  phase TEXT NOT NULL CHECK(phase IN ('qa', 'check_in')),
  pin_sha TEXT,
  qa_task_id TEXT,
  verdict TEXT CHECK(verdict IS NULL OR verdict IN ('pass', 'fail', 'incomplete')),
  verdict_artifact TEXT CHECK(verdict_artifact IS NULL OR json_valid(verdict_artifact)),
  qa_result_json TEXT CHECK(qa_result_json IS NULL OR json_valid(qa_result_json)),
  cause TEXT,
  retired_cause TEXT CHECK(retired_cause IS NULL OR retired_cause IN ('member_reopened', 'member_dropped')),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  closed_at INTEGER,
  PRIMARY KEY (project_id, milestone_id, attempt),
  FOREIGN KEY (project_id, milestone_id) REFERENCES milestones(project_id, id),
  FOREIGN KEY (qa_task_id) REFERENCES tasks(id)
) STRICT;

CREATE UNIQUE INDEX IF NOT EXISTS milestone_barriers_one_running
  ON milestone_barriers (project_id, milestone_id)
  WHERE state = 'running';

CREATE UNIQUE INDEX IF NOT EXISTS milestone_barriers_qa_task
  ON milestone_barriers (qa_task_id)
  WHERE qa_task_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS milestone_wakeups (
  id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  milestone_id TEXT NOT NULL,
  attempt INTEGER NOT NULL CHECK(attempt >= 0),
  transition TEXT NOT NULL CHECK(transition IN (
    'milestone_barrier_ready',
    'milestone_qa_reported',
    'milestone_qa_failed',
    'milestone_checkin_raised',
    'milestone_redirected',
    'milestone_attempt_retired',
    'milestone_settled'
  )),
  cause_key TEXT NOT NULL,
  payload TEXT NOT NULL CHECK(json_valid(payload)),
  created_at INTEGER NOT NULL,
  settled_at INTEGER,
  acknowledged_by TEXT,
  FOREIGN KEY (project_id, milestone_id) REFERENCES milestones(project_id, id)
) STRICT;

CREATE UNIQUE INDEX IF NOT EXISTS milestone_wakeups_cause
  ON milestone_wakeups (project_id, milestone_id, attempt, transition, cause_key);
