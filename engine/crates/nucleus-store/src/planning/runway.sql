CREATE TABLE IF NOT EXISTS lane_runways (
  project_id TEXT NOT NULL, lane_key TEXT NOT NULL,
  mode TEXT NOT NULL CHECK(mode IN ('ready','active','paused')),
  PRIMARY KEY(project_id, lane_key),
  FOREIGN KEY(project_id, lane_key) REFERENCES planning_lanes(project, id)
) STRICT;

CREATE TABLE IF NOT EXISTS lane_runway_items (
  project_id TEXT NOT NULL, lane_key TEXT NOT NULL, id TEXT NOT NULL,
  position INTEGER NOT NULL CHECK(position >= 0),
  definition TEXT NOT NULL CHECK(json_valid(definition)),
  status TEXT NOT NULL CHECK(status IN ('pending','current','done')),
  PRIMARY KEY(project_id, lane_key, id),
  UNIQUE(project_id, lane_key, position),
  FOREIGN KEY(project_id, lane_key) REFERENCES lane_runways(project_id, lane_key),
  CHECK(json_type(definition, '$.title') IS 'text' AND length(trim(definition ->> '$.title')) > 0),
  CHECK(CASE definition ->> '$.type'
    WHEN 'phase' THEN json_type(definition, '$.intent') IS 'text'
    WHEN 'gate' THEN CASE definition ->> '$.kind'
      WHEN 'wait' THEN json_type(definition, '$.targets') IS 'array'
                       AND json_array_length(definition, '$.targets') > 0
      WHEN 'ui_check' THEN json_type(definition, '$.targets') IS NULL
      WHEN 'decision' THEN json_type(definition, '$.targets') IS NULL
      ELSE 0 END
    ELSE 0 END)
) STRICT;
CREATE UNIQUE INDEX IF NOT EXISTS lane_runway_one_current
  ON lane_runway_items(project_id, lane_key) WHERE status='current';

CREATE TABLE IF NOT EXISTS lane_runway_history (
  id INTEGER PRIMARY KEY, project_id TEXT NOT NULL, lane_key TEXT NOT NULL,
  actor TEXT NOT NULL, at_ms INTEGER NOT NULL,
  summary TEXT NOT NULL CHECK(instr(summary, char(10)) = 0 AND instr(summary, char(13)) = 0),
  FOREIGN KEY(project_id, lane_key) REFERENCES lane_runways(project_id, lane_key)
) STRICT;
CREATE INDEX IF NOT EXISTS lane_runway_history_lane
  ON lane_runway_history(project_id, lane_key, id);

CREATE TABLE IF NOT EXISTS task_runway_links (
  task_id TEXT PRIMARY KEY REFERENCES tasks(id),
  project_id TEXT NOT NULL, lane_key TEXT NOT NULL,
  -- A settled task keeps its phase identity even if an edit removes that phase.
  phase_id TEXT NOT NULL,
  FOREIGN KEY(project_id, lane_key) REFERENCES lane_runways(project_id, lane_key)
) STRICT;
CREATE INDEX IF NOT EXISTS task_runway_links_phase
  ON task_runway_links(project_id, lane_key, phase_id);
