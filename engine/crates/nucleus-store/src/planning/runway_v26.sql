-- An edit after the authorized segment can leave the active grant on an older revision.
WITH latest AS (
  SELECT project_id, lane_key, max(revision) AS revision
  FROM lane_sequence_revisions GROUP BY project_id, lane_key
)
INSERT INTO lane_runways(project_id, lane_key, mode)
SELECT s.project_id, s.lane_key,
  CASE WHEN max(s.status='reached') OR min(s.status='done') OR EXISTS (
    SELECT 1 FROM lane_authorizations a
    WHERE a.project_id=s.project_id AND a.lane_key=s.lane_key AND a.state='active'
  ) THEN 'active' ELSE 'ready' END
FROM latest JOIN lane_steps s USING(project_id, lane_key, revision)
GROUP BY s.project_id, s.lane_key;

WITH latest AS (
  SELECT project_id, lane_key, max(revision) AS revision
  FROM lane_sequence_revisions GROUP BY project_id, lane_key
), steps AS (
  SELECT s.*, min(CASE WHEN s.status<>'done' THEN s.position END)
    OVER (PARTITION BY s.project_id, s.lane_key) AS first_unfinished
  FROM latest JOIN lane_steps s USING(project_id, lane_key, revision)
)
INSERT INTO lane_runway_items(project_id, lane_key, id, position, definition, status)
SELECT s.project_id, s.lane_key, s.id, s.position,
  CASE WHEN s.status='done' OR s.type='stage'
    THEN json_object('type', 'phase', 'title', s.title, 'intent', s.instructions)
    WHEN s.kind='peer_work'
    THEN json_object('type', 'gate', 'title', s.title, 'kind', 'wait', 'targets', json(s.targets))
    ELSE json_object('type', 'gate', 'title', s.title, 'kind',
                     CASE WHEN s.kind='ui_check' THEN 'ui_check' ELSE 'decision' END)
  END,
  CASE WHEN s.status='done' THEN 'done'
    WHEN r.mode='active' AND s.position=s.first_unfinished THEN 'current'
    ELSE 'pending'
  END
FROM steps s JOIN lane_runways r USING(project_id, lane_key);
