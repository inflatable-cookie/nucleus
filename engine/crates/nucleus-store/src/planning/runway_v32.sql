-- Historical waits stay finished. Unfinished waits stay held for an operator.
INSERT INTO lane_runway_items(project_id, lane_key, id, position, definition, status)
SELECT project_id, lane_key, id, position,
  CASE WHEN definition ->> '$.type' = 'gate' AND definition ->> '$.kind' = 'wait'
    THEN CASE WHEN status = 'done'
      THEN json_object('type', 'phase', 'title', definition ->> '$.title', 'intent', '')
      ELSE json_object('type', 'gate', 'title', definition ->> '$.title', 'kind', 'decision')
    END
    ELSE definition
  END,
  status
FROM lane_runway_items_v31;
DROP TABLE lane_runway_items_v31;
