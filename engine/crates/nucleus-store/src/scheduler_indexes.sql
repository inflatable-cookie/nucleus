-- All entries share the key 1, so SQLite can seek by the implicit rowid
-- suffix and read the active page in admission order.
CREATE INDEX IF NOT EXISTS active_backstop_tasks ON tasks ((phase NOT IN ('done','cancelled') OR run IS NOT NULL))
  WHERE (phase NOT IN ('done','cancelled') OR run IS NOT NULL) = 1
    AND (run IS NOT NULL OR phase NOT IN ('report_ready','blocked','error')
         OR phase = 'report_ready' AND coalesce(json_extract(report_task, '$.notice_attempted'), 0) = 0)
    AND (run IS NOT NULL OR coalesce(json_extract(question, '$.operator_decline'), '') != 'notified');

CREATE INDEX IF NOT EXISTS pending_prerequisite_waits ON task_prerequisite_waits (task_id)
  WHERE released_at_ms IS NULL;

CREATE INDEX IF NOT EXISTS slot_candidate_tasks ON tasks (phase)
  WHERE phase IN ('queued', 'working', 'reviewing') AND hold IS NULL AND question IS NULL;
