CREATE TABLE lane_step_wakeups (
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL, lane_key TEXT NOT NULL, revision INTEGER NOT NULL,
  step_id TEXT NOT NULL, transition TEXT NOT NULL, cause TEXT NOT NULL,
  payload TEXT NOT NULL CHECK(json_valid(payload)),
  created_at INTEGER NOT NULL, settled_at INTEGER, acknowledged_by TEXT,
  UNIQUE(project_id, lane_key, revision, step_id, transition, cause),
  FOREIGN KEY(project_id, lane_key, revision, step_id) REFERENCES lane_steps(project_id, lane_key, revision, id)
) STRICT;
CREATE INDEX lane_step_pending_attention ON lane_step_wakeups(project_id, lane_key, revision, created_at)
WHERE settled_at IS NULL;

CREATE INDEX lane_step_leads_item ON lane_step_leads(project_id, lead_id, lane_key, revision);
ALTER TABLE checkpoint_checkins ADD COLUMN handoff_actor TEXT;
