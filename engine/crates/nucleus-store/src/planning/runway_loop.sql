CREATE TABLE IF NOT EXISTS lane_runway_loop (
  project_id TEXT NOT NULL, lane_key TEXT NOT NULL,
  signals TEXT NOT NULL DEFAULT '{}' CHECK(json_valid(signals)),
  actor TEXT, acted_through INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY(project_id, lane_key),
  FOREIGN KEY(project_id, lane_key) REFERENCES lane_runways(project_id, lane_key)
) STRICT;

CREATE TABLE IF NOT EXISTS lane_runway_wakeups (
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL, lane_key TEXT NOT NULL,
  created_at INTEGER NOT NULL, signals TEXT NOT NULL CHECK(json_valid(signals)),
  sent_through INTEGER, reminder_id TEXT UNIQUE, settled_at INTEGER, acknowledged_by TEXT,
  stalled INTEGER NOT NULL DEFAULT 0 CHECK(stalled IN (0,1)),
  FOREIGN KEY(project_id, lane_key) REFERENCES lane_runways(project_id, lane_key)
) STRICT;
CREATE UNIQUE INDEX IF NOT EXISTS lane_runway_one_wakeup
  ON lane_runway_wakeups(project_id, lane_key) WHERE settled_at IS NULL;
CREATE INDEX IF NOT EXISTS lane_runway_wakeup_history
  ON lane_runway_wakeups(project_id, lane_key, sent_through);

CREATE VIEW IF NOT EXISTS lane_wakeup_deliveries AS
  SELECT id, project_id, lane_key, settled_at FROM lane_step_wakeups
  UNION ALL SELECT id, project_id, lane_key, settled_at FROM lane_runway_wakeups
  UNION ALL SELECT reminder_id, project_id, lane_key, settled_at
    FROM lane_runway_wakeups WHERE reminder_id IS NOT NULL;
