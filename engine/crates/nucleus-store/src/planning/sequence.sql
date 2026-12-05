CREATE TABLE lane_sequence_revisions (
  project_id TEXT NOT NULL, lane_key TEXT NOT NULL, revision INTEGER NOT NULL CHECK(revision > 0),
  actor TEXT NOT NULL, reason TEXT NOT NULL, created_at INTEGER NOT NULL,
  PRIMARY KEY(project_id, lane_key, revision),
  FOREIGN KEY(project_id, lane_key) REFERENCES planning_lanes(project, id)
) STRICT;
CREATE TABLE lane_steps (
  id TEXT NOT NULL, project_id TEXT NOT NULL, lane_key TEXT NOT NULL, revision INTEGER NOT NULL,
  position INTEGER NOT NULL CHECK(position >= 0), type TEXT NOT NULL CHECK(type IN ('stage','checkpoint')),
  kind TEXT, title TEXT NOT NULL CHECK(length(trim(title)) > 0), instructions TEXT NOT NULL,
  status TEXT NOT NULL CHECK(status IN ('pending','active','halted','done','reached')),
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  PRIMARY KEY(id, revision), UNIQUE(project_id, lane_key, revision, position),
  UNIQUE(project_id, lane_key, revision, id),
  FOREIGN KEY(project_id, lane_key, revision) REFERENCES lane_sequence_revisions(project_id, lane_key, revision),
  CHECK((type='stage' AND kind IS NULL) OR (type='checkpoint' AND kind IS NOT NULL AND kind IN ('operator_review','ui_check','decision','replan')))
) STRICT;
CREATE TABLE lane_step_leads (
  step_id TEXT NOT NULL, revision INTEGER NOT NULL, project_id TEXT NOT NULL, lane_key TEXT NOT NULL,
  position INTEGER NOT NULL CHECK(position >= 0), lead_id TEXT NOT NULL, task_id TEXT REFERENCES tasks(id),
  assessment TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  PRIMARY KEY(step_id, revision, lead_id), UNIQUE(step_id, revision, position),
  UNIQUE(project_id, lane_key, revision, lead_id),
  FOREIGN KEY(project_id, lane_key, revision, step_id) REFERENCES lane_steps(project_id, lane_key, revision, id),
  FOREIGN KEY(project_id, lead_id) REFERENCES planning_items(project, id)
) STRICT;
CREATE TRIGGER lane_step_leads_stage_only BEFORE INSERT ON lane_step_leads
WHEN (SELECT type FROM lane_steps WHERE id=NEW.step_id AND revision=NEW.revision) IS NOT 'stage'
BEGIN
  SELECT RAISE(ABORT, 'lead membership requires a stage');
END;
CREATE TABLE lane_authorizations (
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL, lane_key TEXT NOT NULL, revision INTEGER NOT NULL,
  start_step_id TEXT NOT NULL, end_step_id TEXT, actor TEXT NOT NULL, source TEXT NOT NULL,
  authorized_at INTEGER NOT NULL, state TEXT NOT NULL CHECK(state IN ('active','superseded','revoked')),
  ended_at INTEGER, reason TEXT NOT NULL, ended_by TEXT, end_reason TEXT,
  FOREIGN KEY(project_id, lane_key, revision, start_step_id) REFERENCES lane_steps(project_id, lane_key, revision, id),
  FOREIGN KEY(project_id, lane_key, revision, end_step_id) REFERENCES lane_steps(project_id, lane_key, revision, id)
) STRICT;
CREATE UNIQUE INDEX lane_one_active_authorization ON lane_authorizations(project_id,lane_key) WHERE state='active';
CREATE TABLE checkpoint_checkins (
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL, lane_key TEXT NOT NULL, revision INTEGER NOT NULL,
  step_id TEXT, cause_key TEXT NOT NULL, decision_id TEXT, handoff_summary TEXT, options_json TEXT CHECK(options_json IS NULL OR json_valid(options_json)),
  response TEXT, response_actor TEXT, responded_at INTEGER, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  UNIQUE(project_id,lane_key,revision,cause_key),
  FOREIGN KEY(project_id,lane_key,revision) REFERENCES lane_sequence_revisions(project_id,lane_key,revision),
  FOREIGN KEY(project_id,lane_key,revision,step_id) REFERENCES lane_steps(project_id,lane_key,revision,id),
  FOREIGN KEY(project_id,decision_id) REFERENCES planning_decisions(project,id)
) STRICT;
