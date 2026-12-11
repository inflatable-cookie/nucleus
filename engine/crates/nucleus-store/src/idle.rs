//! How long tasks sit between role turns, and what each stretch waited on.

use rusqlite::{OptionalExtension, params};

use crate::{Store, StoreError};

/// At most one open segment per task. Closed segments are kept for two weeks.
pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS task_idle (
    task_id TEXT NOT NULL REFERENCES tasks(id),
    cause TEXT NOT NULL,
    holds_slot INTEGER NOT NULL CHECK (holds_slot IN (0, 1)),
    since_ms INTEGER NOT NULL,
    until_ms INTEGER
) STRICT;
CREATE UNIQUE INDEX IF NOT EXISTS open_task_idle ON task_idle(task_id) WHERE until_ms IS NULL;
CREATE INDEX IF NOT EXISTS closed_task_idle ON task_idle(until_ms);
DELETE FROM task_idle WHERE until_ms < (unixepoch() - 14 * 24 * 60 * 60) * 1000;";

/// One cause a task waited on between role turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleSegment {
    pub task_id: String,
    pub cause: String,
    pub holds_slot: bool,
    pub since_ms: i64,
    /// Absent while the task is still waiting.
    pub until_ms: Option<i64>,
}

impl Store {
    /// Record what a task waits on now: a cause and whether it holds a slot, or
    /// nothing while a role works. An unchanged cause extends the open segment.
    /// Only a task which has sent a run is between turns.
    ///
    /// # Errors
    /// Returns an error if the segment cannot be read or written.
    pub fn record_idle(
        &self,
        task: &str,
        idle: Option<(&str, bool)>,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let open = self
            .connection
            .prepare_cached(
                "SELECT cause, holds_slot FROM task_idle WHERE task_id=?1 AND until_ms IS NULL",
            )?
            .query_row([task], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
            })
            .optional()?;
        if open.as_ref().map(|(cause, held)| (cause.as_str(), *held)) == idle {
            return Ok(());
        }
        if open.is_some() {
            self.connection
                .prepare_cached(
                    "UPDATE task_idle SET until_ms=?2 WHERE task_id=?1 AND until_ms IS NULL",
                )?
                .execute(params![task, now_ms])?;
        }
        if let Some((cause, held)) = idle {
            self.connection
                .prepare_cached(
                    "INSERT INTO task_idle (task_id, cause, holds_slot, since_ms)
                     SELECT ?1, ?2, ?3, ?4 WHERE EXISTS
                       (SELECT 1 FROM events WHERE task_id=?1 AND kind='host_send')",
                )?
                .execute(params![task, cause, held, now_ms])?;
        }
        Ok(())
    }

    /// Read the segments still open or ending after `from_ms`, by task and time.
    ///
    /// # Errors
    /// Returns an error if the segments cannot be read.
    pub fn idle_segments(&self, from_ms: i64) -> Result<Vec<IdleSegment>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT task_id, cause, holds_slot, since_ms, until_ms FROM task_idle
             WHERE until_ms IS NULL OR until_ms > ?1 ORDER BY task_id, since_ms, rowid",
        )?;
        let rows = query.query_map([from_ms], |row| {
            Ok(IdleSegment {
                task_id: row.get(0)?,
                cause: row.get(1)?,
                holds_slot: row.get(2)?,
                since_ms: row.get(3)?,
                until_ms: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}
