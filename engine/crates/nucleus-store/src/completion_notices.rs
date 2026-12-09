//! Closeout completion notices and task watcher subscriptions.

use nucleus_core::Task;
use rusqlite::{OptionalExtension, Transaction, params};

use crate::{EventDraft, Store, StoreError, TaskRow, append, load, one_row};

/// Pending completion notice recipient (`None` for the dispatching planner, `Some(thread)` for a watcher).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionNotice {
    pub watcher: Option<String>,
    pub retry: bool,
}

impl Store {
    /// First attempt (false), sole retry (true), or no pending origin closeout notice.
    ///
    /// # Errors
    /// Returns an error if the notice cannot be read.
    pub fn completion_notice(&self, id: &str) -> Result<Option<bool>, StoreError> {
        self.completion_notice_for(id, None)
    }

    /// First attempt (false), sole retry (true), or no pending closeout notice for one recipient.
    ///
    /// # Errors
    /// Returns an error if the notice cannot be read.
    pub fn completion_notice_for(
        &self,
        id: &str,
        watcher: Option<&str>,
    ) -> Result<Option<bool>, StoreError> {
        Ok(self
            .connection
            .query_row(
                "SELECT retry FROM completion_notices WHERE task_id=?1 AND recipient=?2 AND retry IS NOT NULL",
                params![id, watcher.unwrap_or("")],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// All pending closeout notice recipients for a task (origin planner first, then watchers).
    ///
    /// # Errors
    /// Returns an error if the notices cannot be read.
    pub fn completion_notices(&self, id: &str) -> Result<Vec<CompletionNotice>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT CASE WHEN recipient = '' THEN NULL ELSE recipient END, retry
             FROM completion_notices WHERE task_id=?1 AND retry IS NOT NULL ORDER BY recipient",
        )?;
        let rows = query.query_map([id], |row| {
            Ok(CompletionNotice {
                watcher: row.get(0)?,
                retry: row.get(1)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Claim or reopen the exact pending attempt for one recipient together with its native evidence.
    ///
    /// # Errors
    /// Returns an error if the occurrence changed or the evidence cannot be saved.
    pub fn set_completion_notice(
        &mut self,
        id: &str,
        watcher: Option<&str>,
        expected: Option<bool>,
        next: Option<bool>,
        audit: &EventDraft,
    ) -> Result<(), StoreError> {
        let tx = self.connection.transaction()?;
        one_row(tx.execute(
            "UPDATE completion_notices SET retry=?4 WHERE task_id=?1 AND recipient=?2 AND retry IS ?3",
            params![id, watcher.unwrap_or(""), expected, next],
        )?)?;
        append(&tx, id, audit)?;
        Ok(tx.commit()?)
    }

    /// Subscribe `thread` to a non-terminal task's completion notice in one transaction.
    /// Returns `None` when the task does not exist, or `(row, true)` when subscribed.
    ///
    /// # Errors
    /// Returns an error if the task or watcher table cannot be updated.
    pub fn watch_task(
        &mut self,
        id: &str,
        thread: &str,
        now_ms: i64,
    ) -> Result<Option<(TaskRow, bool)>, StoreError> {
        let tx = self.write_transaction()?;
        let Some(row) = load(&tx, id)? else {
            return Ok(None);
        };
        if row.task.phase().is_terminal() {
            return Ok(Some((row, false)));
        }
        tx.execute(
            "INSERT OR IGNORE INTO task_watchers (task_id, thread, added_at_ms) VALUES (?1, ?2, ?3)",
            params![id, thread, now_ms],
        )?;
        tx.commit()?;
        Ok(Some((row, true)))
    }

    /// Remove `thread` from a task's watchers in one transaction.
    /// Returns `None` when the task does not exist.
    ///
    /// # Errors
    /// Returns an error if the task or watcher table cannot be updated.
    pub fn unwatch_task(&mut self, id: &str, thread: &str) -> Result<Option<TaskRow>, StoreError> {
        let tx = self.write_transaction()?;
        let Some(row) = load(&tx, id)? else {
            return Ok(None);
        };
        tx.execute(
            "DELETE FROM task_watchers WHERE task_id = ?1 AND thread = ?2",
            params![id, thread],
        )?;
        tx.commit()?;
        Ok(Some(row))
    }

    /// Watcher count for `id`, and whether `thread` is currently watching.
    ///
    /// # Errors
    /// Returns an error if the watcher summary cannot be read.
    pub fn watcher_summary(
        &self,
        id: &str,
        thread: Option<&str>,
    ) -> Result<(usize, bool), StoreError> {
        let (count, watching): (i64, bool) = self.connection.query_row(
            "SELECT count(*), coalesce(max(CASE WHEN ?2 IS NOT NULL AND thread = ?2 THEN 1 ELSE 0 END), 0)
             FROM task_watchers WHERE task_id = ?1",
            params![id, thread],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok((usize::try_from(count).unwrap_or_default(), watching))
    }

    /// Whether this closeout owes the dispatching planner a completion notice
    /// (rulings 55 and 42). A report-only task that already sent its report
    /// notice is not owed a second one.
    pub(super) fn completion_notice_owed(task: &Task) -> bool {
        // A lane-less report is the origin notice and shares its durable queue.
        if task.text_report().is_some() {
            return true;
        }
        if task
            .report_task()
            .is_some_and(|report| report.notice_attempted)
        {
            return false;
        }
        nucleus_core::profiles::BriefPolicy::parse(&task.brief().text)
            .is_ok_and(|policy| policy.notifies_origin_on_closeout())
    }

    /// Record closeout completion notices for the task's origin (when owed) and
    /// every explicitly registered watcher, then clear its active watchers.
    pub(crate) fn enqueue_completion_notices(
        tx: &Transaction<'_>,
        task: &Task,
        origin_owed: bool,
    ) -> Result<(), StoreError> {
        let id = &task.identity().id;
        if origin_owed {
            tx.execute(
                "INSERT OR IGNORE INTO completion_notices (task_id, recipient, retry) VALUES (?1, '', 0)",
                [id],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO completion_notices (task_id, recipient, retry)
                 SELECT task_id, thread, 0 FROM task_watchers
                 WHERE task_id = ?1 AND (?2 IS NULL OR thread != ?2)",
                params![id, task.identity().origin_thread.as_deref()],
            )?;
        } else {
            tx.execute(
                "INSERT OR IGNORE INTO completion_notices (task_id, recipient, retry)
                 SELECT task_id, thread, 0 FROM task_watchers WHERE task_id = ?1",
                [id],
            )?;
        }
        tx.execute("DELETE FROM task_watchers WHERE task_id = ?1", [id])?;
        Ok(())
    }
}
