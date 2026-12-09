//! Periodic housekeeping cadence, archived-thread pruning, and terminal archive settlement.

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, params};

use crate::{Store, StoreError, TaskRow};

pub(crate) const ARCHIVE_DUE: &str = "SELECT id FROM tasks WHERE id > ?1 AND archive_settled = 0
    AND phase IN ('done','cancelled') AND run IS NULL AND hold IS NULL
    UNION SELECT n.task_id FROM completion_notices n INDEXED BY pending_completion_notices
    CROSS JOIN tasks t ON t.id=n.task_id
    WHERE n.task_id > ?1 AND n.retry IS NOT NULL AND t.phase IN ('done','cancelled') AND t.run IS NULL
    AND NOT EXISTS (SELECT 1 FROM events e WHERE e.task_id = t.id AND e.kind = 'project_removed')
    ORDER BY 1 LIMIT ?2";

pub type PruneOwners = BTreeMap<String, (String, Option<(i64, u32)>)>;

impl Store {
    /// Claim a periodic service pass, including across restarts.
    ///
    /// # Errors
    /// Returns a database error if the claim cannot be recorded.
    pub fn start_housekeeping(
        &self,
        name: &str,
        now: i64,
        interval: i64,
    ) -> Result<bool, StoreError> {
        Ok(self.connection.execute(
            "INSERT INTO housekeeping_runs VALUES (?1, ?2, ?2+30000)
            ON CONFLICT(name) DO UPDATE SET started_ms=excluded.started_ms, next_batch_ms=excluded.next_batch_ms
            WHERE next_batch_ms<=?2 OR (next_batch_ms IS NULL AND started_ms<=?2-?3)",
            params![name, now, interval],
        )? == 1)
    }

    /// End a drained sweep; a partial sweep remains due on the next eligible scheduler scan.
    ///
    /// # Errors
    /// Returns a database error if the cadence cannot be saved.
    pub fn finish_housekeeping(&self, name: &str) -> Result<(), StoreError> {
        let tx = self.connection.unchecked_transaction()?;
        tx.execute(
            "UPDATE housekeeping_runs SET next_batch_ms=NULL WHERE name=?1",
            [name],
        )?;
        if name == "archived_threads" {
            tx.execute("DELETE FROM thread_prune_refusals", [])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Refusals recorded during the current archived-thread sweep.
    ///
    /// # Errors
    /// Returns a database error if the refusals cannot be read.
    pub fn prune_refusals(
        &self,
    ) -> Result<std::collections::HashMap<(String, i64), i64>, StoreError> {
        let mut query = self
            .connection
            .prepare("SELECT thread, archived_ms, attempts FROM thread_prune_refusals")?;
        let rows = query.query_map([], |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Record a refusal; permanent refusals consume the retry allowance at once.
    ///
    /// # Errors
    /// Returns a database error if the refusal cannot be recorded.
    pub fn record_prune_refusal(
        &self,
        thread: &str,
        stamp: i64,
        busy: bool,
    ) -> Result<(), StoreError> {
        self.connection.execute("INSERT INTO thread_prune_refusals VALUES (?1, ?2, ?3) ON CONFLICT(thread, archived_ms) DO UPDATE SET attempts=CASE WHEN ?3=1 THEN attempts+1 ELSE ?3 END", params![thread, stamp, if busy { 1 } else { 3 }])?;
        Ok(())
    }

    /// Native thread IDs owned exclusively by finished tasks and their prior prune attempts.
    ///
    /// # Errors
    /// Returns a database error if ownership cannot be read.
    pub fn prune_owners(&self) -> Result<PruneOwners, StoreError> {
        let mut query=self.connection.prepare_cached("WITH owned(task,thread,terminal) AS (
          SELECT id,thread,phase IN ('done','cancelled') AND run IS NULL FROM task_titles JOIN tasks ON tasks.id=task_titles.task_id
          UNION ALL SELECT id,json_extract(threads,'$.worker'),phase IN ('done','cancelled') AND run IS NULL FROM tasks
          UNION ALL SELECT id,json_extract(threads,'$.reviewer'),phase IN ('done','cancelled') AND run IS NULL FROM tasks
          UNION ALL SELECT tasks.id,workers.value,phase IN ('done','cancelled') AND run IS NULL FROM tasks, json_each(threads,'$.rotated_workers') workers
          UNION ALL SELECT id,origin_thread,0 FROM tasks
        ) SELECT o.thread,min(o.task),p.archived_ms,p.attempts FROM owned o
          LEFT JOIN thread_prune_attempts p ON p.thread=o.thread WHERE o.thread IS NOT NULL
          GROUP BY o.thread HAVING min(o.terminal)=1 AND count(DISTINCT o.task)=1")?;
        let rows = query.query_map([], |row| {
            Ok((
                row.get(0)?,
                (row.get(1)?, row.get::<_, Option<i64>>(2)?.zip(row.get(3)?)),
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Claim one deletion after a fresh inventory of the exact archive occurrence.
    ///
    /// # Errors
    /// Returns a database error if the attempt cannot be recorded.
    pub fn claim_thread_prune(&self, thread: &str, archived_ms: i64) -> Result<bool, StoreError> {
        Ok(self.connection.execute("INSERT INTO thread_prune_attempts VALUES (?1,?2,1)
           ON CONFLICT(thread) DO UPDATE SET archived_ms=?2, attempts=CASE WHEN archived_ms=?2 THEN attempts+1 ELSE 1 END
           WHERE archived_ms<>?2 OR attempts<4", params![thread,archived_ms])? == 1)
    }

    /// Release the prune intent once T3 confirms deletion of this occurrence.
    ///
    /// # Errors
    /// Returns a database error if the intent cannot be cleared.
    pub fn confirm_thread_prune(&self, thread: &str, archived_ms: i64) -> Result<(), StoreError> {
        self.connection.execute(
            "DELETE FROM thread_prune_attempts WHERE thread=?1 AND archived_ms=?2",
            params![thread, archived_ms],
        )?;
        Ok(())
    }

    /// Page terminal tasks with unfinished archival or undelivered notices.
    /// # Errors
    /// Returns an error if the pending archive page cannot be read.
    pub fn archive_due_ids(
        &self,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<String>, StoreError> {
        let mut query = self.connection.prepare_cached(ARCHIVE_DUE)?;
        let rows = query.query_map(params![after.unwrap_or_default(), limit], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Whether the exact terminal row still owes thread and checkout housekeeping.
    ///
    /// # Errors
    /// Returns an error if the receipt cannot be read.
    pub fn terminal_archive_pending(&self, row: &TaskRow) -> Result<bool, StoreError> {
        Ok(self.connection.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM tasks WHERE id = ?1 AND version = ?2
             AND archive_settled = 0 AND phase IN ('done','cancelled') AND run IS NULL AND hold IS NULL)",
        )?.query_row(params![row.task.identity().id, row.version], |row| row.get(0))?)
    }

    /// Find a settled task whose parent or retained role appears open in the shell.
    ///
    /// # Errors
    /// Returns an error if the stored binding cannot be read.
    pub fn settled_archive_binding(
        &self,
        id: &str,
        thread: &str,
        parent: bool,
    ) -> Result<Option<(String, i64)>, StoreError> {
        Ok(self.connection.prepare_cached(
            "SELECT repository, version FROM tasks WHERE id = ?1 AND archive_settled = 1
             AND phase IN ('done','cancelled') AND run IS NULL AND hold IS NULL
             AND (?3 OR ?2 IN (json_extract(threads, '$.worker'), json_extract(threads, '$.reviewer'))
                 OR ?2 IN (SELECT value FROM json_each(threads,'$.rotated_workers')))
             AND NOT EXISTS (SELECT 1 FROM events WHERE task_id = ?1 AND kind = 'project_removed')",
        )?.query_row(params![id, thread, parent], |row| Ok((row.get(0)?, row.get(1)?))).optional()?)
    }

    /// Record or reopen housekeeping for the observed task version.
    ///
    /// # Errors
    /// Returns an error if the receipt cannot be saved.
    pub fn set_archive_settled(
        &self,
        id: &str,
        version: i64,
        settled: bool,
    ) -> Result<bool, StoreError> {
        Ok(self.connection.prepare_cached(
            "UPDATE tasks SET archive_settled = ?3 WHERE id = ?1 AND version = ?2
             AND archive_settled != ?3 AND phase IN ('done','cancelled') AND run IS NULL AND hold IS NULL
             AND NOT EXISTS (SELECT 1 FROM events WHERE task_id = ?1 AND kind = 'project_removed')",
        )?.execute(params![id, version, settled])? == 1)
    }
}
