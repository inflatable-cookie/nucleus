//! Durable task checkout-path claims and reverse lookups.

use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, params};

use crate::{Store, StoreError};

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS checkout_path_owners (
        path TEXT PRIMARY KEY,
        task_id TEXT NOT NULL REFERENCES tasks(id)
    ) STRICT;
    CREATE INDEX IF NOT EXISTS task_checkout_path_idx
        ON tasks(checkout_path) WHERE checkout_path IS NOT NULL;
    CREATE UNIQUE INDEX IF NOT EXISTS active_task_checkout_path
        ON tasks(checkout_path)
        WHERE checkout_path IS NOT NULL AND phase NOT IN ('done', 'cancelled');";

fn path_text(path: &Path) -> Result<&str, StoreError> {
    path.to_str().ok_or(StoreError::PlanningInput(
        crate::planning::INVALID_PLANNING_INPUT,
    ))
}

impl Store {
    /// Read the task's durably recorded checkout path, if one has been claimed.
    ///
    /// # Errors
    /// Returns an error if the task row cannot be read.
    pub fn task_checkout_path(&self, id: &str) -> Result<Option<PathBuf>, StoreError> {
        let recorded: Option<String> = self
            .connection
            .prepare_cached("SELECT checkout_path FROM tasks WHERE id = ?1")?
            .query_row([id], |row| row.get(0))
            .optional()?
            .flatten();
        Ok(recorded.map(PathBuf::from))
    }

    /// Whether no unfinished task and no unresolved cleanup obligation records `path`.
    ///
    /// # Errors
    /// Returns an error if the database cannot be read.
    pub fn checkout_path_free(&self, path: &Path) -> Result<bool, StoreError> {
        let path = path_text(path)?;
        let occupied: bool = self
            .connection
            .prepare_cached(
                "SELECT EXISTS (
                    SELECT 1 FROM tasks
                    WHERE checkout_path = ?1 AND phase NOT IN ('done', 'cancelled')
                 ) OR EXISTS (
                    SELECT 1 FROM task_checkout_cleanup c
                    JOIN tasks t ON t.id = c.task_id
                    JOIN events e ON e.sequence = c.opened
                    WHERE c.resolved IS NULL
                      AND (t.checkout_path = ?1 OR json_extract(e.detail, '$.checkout') = ?1)
                 )",
            )?
            .query_row([path], |row| row.get(0))?;
        Ok(!occupied)
    }

    /// Atomically claim `path` for an unfinished task before creating its worktree.
    /// Returns `true` if this task now owns `path` (including when it already recorded it),
    /// or `false` if another unfinished task, unresolved cleanup obligation, or prior claim
    /// prevents claiming `path`.
    ///
    /// # Errors
    /// Returns an error if the write transaction cannot be committed.
    pub fn claim_checkout_path(&mut self, id: &str, path: &Path) -> Result<bool, StoreError> {
        let path = path_text(path)?;
        let tx = self.write_transaction()?;
        let existing: Option<Option<String>> = tx
            .query_row(
                "SELECT checkout_path FROM tasks WHERE id = ?1 AND phase NOT IN ('done', 'cancelled')",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(existing) = existing else {
            return Ok(false);
        };
        if let Some(existing) = existing {
            return Ok(existing == path);
        }
        let occupied: bool = tx.query_row(
            "SELECT EXISTS (
                SELECT 1 FROM tasks
                WHERE checkout_path = ?1 AND phase NOT IN ('done', 'cancelled')
             ) OR EXISTS (
                SELECT 1 FROM task_checkout_cleanup c
                JOIN tasks t ON t.id = c.task_id
                JOIN events e ON e.sequence = c.opened
                WHERE c.resolved IS NULL
                  AND (t.checkout_path = ?1 OR json_extract(e.detail, '$.checkout') = ?1)
             )",
            [path],
            |row| row.get(0),
        )?;
        if occupied {
            return Ok(false);
        }
        let changed = tx.execute(
            "UPDATE tasks SET checkout_path = ?2
             WHERE id = ?1 AND checkout_path IS NULL AND phase NOT IN ('done', 'cancelled')",
            params![id, path],
        )?;
        if changed == 1 {
            tx.execute(
                "INSERT INTO checkout_path_owners (path, task_id) VALUES (?1, ?2)
                 ON CONFLICT(path) DO UPDATE SET task_id = excluded.task_id",
                params![path, id],
            )?;
        }
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Whether another task claimed `path` more recently than `id` (regardless
    /// of whether that successor is still active or already finished).
    ///
    /// # Errors
    /// Returns an error if the database cannot be read.
    pub fn checkout_path_owned_by_other_task(
        &self,
        id: &str,
        path: &Path,
    ) -> Result<bool, StoreError> {
        let path = path_text(path)?;
        Ok(self
            .connection
            .prepare_cached(
                "SELECT EXISTS (
                    SELECT 1 FROM checkout_path_owners
                    WHERE path = ?1 AND task_id <> ?2
                 )",
            )?
            .query_row(params![path, id], |row| row.get(0))?)
    }

    /// All tasks (active or terminal) that have recorded `path` as their checkout.
    ///
    /// # Errors
    /// Returns an error if the database cannot be read.
    pub fn tasks_with_checkout_path(&self, path: &Path) -> Result<Vec<String>, StoreError> {
        let path = path_text(path)?;
        let mut query = self
            .connection
            .prepare_cached("SELECT id FROM tasks WHERE checkout_path = ?1")?;
        let rows = query.query_map([path], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Settled terminal tasks that recorded `path`, for archive-reopen reverse lookup.
    ///
    /// # Errors
    /// Returns an error if the database cannot be read.
    pub fn settled_archive_tasks_for_checkout(
        &self,
        path: &Path,
    ) -> Result<Vec<(String, String, i64)>, StoreError> {
        let path = path_text(path)?;
        let mut query = self.connection.prepare_cached(
            "SELECT id, repository, version FROM tasks
             WHERE checkout_path = ?1 AND archive_settled = 1
               AND phase IN ('done','cancelled') AND run IS NULL AND hold IS NULL
               AND NOT EXISTS (SELECT 1 FROM events WHERE task_id = tasks.id AND kind = 'project_removed')",
        )?;
        let rows = query.query_map([path], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}
