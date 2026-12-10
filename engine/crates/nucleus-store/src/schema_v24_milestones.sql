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

CREATE TABLE milestone_write_receipts_v24 (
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

INSERT INTO milestone_write_receipts_v24 (
  project_id, receipt_id, request_id, recovery_key, operation, milestone_id,
  expected_revision, resulting_revision, request_digest, actor, recorded_at, response_json
)
SELECT project_id, receipt_id, request_id, recovery_key, operation, milestone_id,
       expected_revision, resulting_revision, request_digest, actor, recorded_at, response_json
FROM milestone_write_receipts;

DROP TABLE milestone_write_receipts;
ALTER TABLE milestone_write_receipts_v24 RENAME TO milestone_write_receipts;

CREATE UNIQUE INDEX IF NOT EXISTS milestone_write_receipts_request
  ON milestone_write_receipts (project_id, request_id)
  WHERE request_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS milestone_write_receipts_recovery
  ON milestone_write_receipts (project_id, recovery_key)
  WHERE recovery_key IS NOT NULL;
