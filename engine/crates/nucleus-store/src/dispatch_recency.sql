CREATE TABLE IF NOT EXISTS dispatch_recency (
    origin TEXT PRIMARY KEY,
    at INTEGER NOT NULL,
    sequence INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

-- SQLite lower() matches the scheduler's ASCII case folding. Clamp negative
-- timestamps and sequences to zero as the seed reader did for historical rows.
INSERT INTO dispatch_recency (origin, at, sequence)
SELECT lower(t.repository), max(e.at, 0), max(e.sequence, 0)
FROM events e JOIN tasks t ON t.id = e.task_id
WHERE e.kind IN ('host_send', 'run_reserved')
ON CONFLICT(origin) DO UPDATE SET at = excluded.at, sequence = excluded.sequence
WHERE (excluded.at, excluded.sequence) > (dispatch_recency.at, dispatch_recency.sequence);

CREATE TRIGGER IF NOT EXISTS dispatch_recency_event AFTER INSERT ON events
WHEN NEW.kind IN ('host_send', 'run_reserved')
BEGIN
    INSERT INTO dispatch_recency (origin, at, sequence)
    SELECT lower(repository), max(NEW.at, 0), max(NEW.sequence, 0)
    FROM tasks WHERE id = NEW.task_id
    ON CONFLICT(origin) DO UPDATE SET at = excluded.at, sequence = excluded.sequence
    WHERE (excluded.at, excluded.sequence) > (dispatch_recency.at, dispatch_recency.sequence);
END;
