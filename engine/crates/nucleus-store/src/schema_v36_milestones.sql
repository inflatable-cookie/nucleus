INSERT INTO milestones_v36 (
  project_id, id, revision, title, scope, target_kind, report_lane_key, status, outcome,
  actor, created_at, updated_at, settled_at, qa_task_id,
  create_request_id, create_request_digest, create_actor
)
SELECT m.project_id, m.id, m.revision, m.title, m.scope, m.target_kind, m.report_lane_key,
       CASE m.status WHEN 'check_in' THEN 'ready' WHEN 'qa_failed' THEN 'open' ELSE m.status END,
       m.outcome, m.actor, m.created_at, m.updated_at, m.settled_at,
       (SELECT b.qa_task_id FROM milestone_barriers b
        WHERE b.project_id = m.project_id AND b.milestone_id = m.id
          AND (b.state = 'running'
               OR (m.status IN ('qa_failed', 'settled', 'cancelled') AND b.state = 'closed'))
        ORDER BY (b.state = 'running') DESC, b.attempt DESC LIMIT 1),
       r.request_id, r.request_digest, r.actor
FROM milestones m
LEFT JOIN milestone_write_receipts r
  ON r.project_id = m.project_id AND r.milestone_id = m.id
  AND r.operation = 'create' AND r.request_id IS NOT NULL;

UPDATE project_tell_deliveries
SET state = json_quote('Superseded'), retry_at = NULL
WHERE state = json_quote('Pending')
  AND id IN (SELECT id FROM milestone_wakeups WHERE settled_at IS NOT NULL);

DROP TABLE milestone_wakeups;
DROP TABLE milestone_barriers;
DROP TABLE milestone_write_receipts;
DROP TABLE milestones;
ALTER TABLE milestones_v36 RENAME TO milestones;
