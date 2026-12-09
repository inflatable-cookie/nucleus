use rusqlite::{OptionalExtension, Row, Transaction, params};

use crate::{EventDraft, Store, StoreError, append};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParentResult {
    Pending,
    Accepted,
}

impl ParentResult {
    fn label(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
        }
    }
}

#[derive(Debug)]
pub struct ParentDelivery {
    pub version: i64,
    pub command: String,
    pub wire: String,
    pub due_ms: i64,
    pub result: ParentResult,
}

pub(super) fn migrate(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch("ALTER TABLE parent_deliveries RENAME TO parent_deliveries_v15;")?;
    tx.execute_batch(include_str!("parent_delivery.sql"))?;
    for refresh in [false, true] {
        let table = if refresh {
            // No longer read or written. Dropping it needs a schema step.
            "parent_refresh_deliveries"
        } else {
            "parent_deliveries"
        };
        tx.execute(
            &format!(
                "INSERT INTO {table} (task_id, version, command, wire, due_ms, result)
                 SELECT task_id, version, command, wire, due_ms,
                        CASE result WHEN 'accepted' THEN 'accepted' ELSE 'pending' END
                 FROM parent_deliveries_v15 WHERE ordinal IN (
                     SELECT max(ordinal) FROM parent_deliveries_v15
                     WHERE refresh=?1 AND command<>'' GROUP BY task_id
                 )"
            ),
            [refresh],
        )?;
    }
    tx.execute_batch("DROP TABLE parent_deliveries_v15;")
}

/// Schema 35 records only a task thread's first message. Holds are re-sent from
/// the task's state (Spec 070 ruling 92), and the refresh rows were never read.
pub(super) fn drop_holds(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "DELETE FROM parent_deliveries
         WHERE wire IS NULL OR json_extract(wire, '$.method') IS NOT 'create';
         DROP TABLE IF EXISTS parent_refresh_deliveries;",
    )
}

fn delivery(row: &Row<'_>) -> rusqlite::Result<ParentDelivery> {
    let result = match row.get_ref(4)?.as_str()? {
        "pending" => ParentResult::Pending,
        "accepted" => ParentResult::Accepted,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok(ParentDelivery {
        version: row.get(0)?,
        command: row.get(1)?,
        wire: row.get(2)?,
        due_ms: row.get(3)?,
        result,
    })
}

impl Store {
    /// Read the task's first message across role and task version changes.
    ///
    /// # Errors
    /// Returns an error if the row cannot be read.
    pub fn current_parent_delivery(
        &self,
        task: &str,
    ) -> Result<Option<ParentDelivery>, StoreError> {
        Ok(self
            .connection
            .prepare_cached(
                "SELECT version, command, wire, due_ms, result
                 FROM parent_deliveries WHERE task_id=?1 AND wire IS NOT NULL",
            )?
            .query_row([task], delivery)
            .optional()?)
    }

    /// Keep the task version that owns an unresolved parent preparation.
    ///
    /// # Errors
    /// Returns an error if the delivery record cannot be read.
    pub fn pending_parent_preparation(&self, task: &str, version: i64) -> Result<bool, StoreError> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM parent_deliveries
             WHERE task_id=?1 AND version=?2 AND result='pending' AND wire IS NOT NULL)",
            params![task, version],
            |row| row.get(0),
        )?)
    }

    /// Freeze one native delivery before crossing the wire, under the task version fence.
    ///
    /// # Errors
    /// Returns an error if persistence fails.
    pub fn freeze_parent_delivery(
        &self,
        task: &str,
        value: &ParentDelivery,
    ) -> Result<bool, StoreError> {
        Ok(self.connection.execute(
            "INSERT INTO parent_deliveries (task_id,version,command,wire,due_ms,result)
             SELECT id,version,?3,?4,?5,'pending' FROM tasks WHERE id=?1 AND version=?2
             ON CONFLICT(task_id) DO UPDATE SET
                 version=excluded.version, command=excluded.command, wire=excluded.wire,
                 due_ms=excluded.due_ms, result='pending'
             WHERE parent_deliveries.version<>excluded.version
                OR parent_deliveries.command<>excluded.command
                OR parent_deliveries.wire IS NULL",
            params![task, value.version, value.command, value.wire, value.due_ms],
        )? == 1)
    }

    /// Update a pending delivery and commit any audit event under the same fence.
    ///
    /// # Errors
    /// Returns an error if persistence fails or the task or intent has changed.
    pub fn update_parent_delivery(
        &mut self,
        task: &str,
        current_version: i64,
        prior: &ParentDelivery,
        next: &ParentDelivery,
        event: Option<&EventDraft>,
    ) -> Result<(), StoreError> {
        let tx = self.connection.transaction()?;
        let count = tx.execute(
            "UPDATE parent_deliveries
             SET version=?5, command=?6, wire=?7, due_ms=?8, result=?11
             WHERE task_id=?1 AND version=?2 AND command=?3 AND result='pending'
               AND wire=?9 AND due_ms=?10
               AND EXISTS (SELECT 1 FROM tasks WHERE id=?1 AND version=?4)",
            params![
                task,
                prior.version,
                prior.command,
                current_version,
                next.version,
                next.command,
                next.wire,
                next.due_ms,
                prior.wire,
                prior.due_ms,
                next.result.label()
            ],
        )?;
        if count != 1 {
            return Err(StoreError::StaleTask);
        }
        if let Some(event) = event {
            append(&tx, task, event)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Update the exact command's outcome and retry deadline.
    ///
    /// # Errors
    /// Returns an error if persistence fails or the task has changed.
    pub fn finish_parent_delivery(
        &self,
        task: &str,
        current_version: i64,
        delivery: &ParentDelivery,
        result: ParentResult,
        due_ms: i64,
    ) -> Result<(), StoreError> {
        let count = self.connection.execute(
            "UPDATE parent_deliveries SET result=?6, due_ms=?7
             WHERE task_id=?1 AND version=?2 AND command=?3 AND (result='accepted')=?4
               AND EXISTS (SELECT 1 FROM tasks WHERE id=?1 AND version=?5)",
            params![
                task,
                delivery.version,
                delivery.command,
                delivery.result == ParentResult::Accepted,
                current_version,
                result.label(),
                due_ms
            ],
        )?;
        if count != 1 {
            return Err(StoreError::StaleTask);
        }
        Ok(())
    }
}
