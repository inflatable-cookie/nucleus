use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{EventDraft, Store, StoreError, append};

const OPENED: &str = "checkout_cleanup_opened";
const RESOLVED: &str = "checkout_cleanup_resolved";

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS task_checkout_cleanup (
        task_id TEXT PRIMARY KEY REFERENCES tasks(id),
        opened INTEGER NOT NULL REFERENCES events(sequence),
        resolved INTEGER REFERENCES events(sequence)
    ) STRICT;
    CREATE INDEX IF NOT EXISTS pending_task_checkout_cleanup ON task_checkout_cleanup(opened)
        WHERE resolved IS NULL;
    CREATE TRIGGER IF NOT EXISTS rearm_checkout_cleanup AFTER UPDATE OF phase ON tasks
        WHEN OLD.phase IN ('done', 'cancelled') AND NEW.phase NOT IN ('done', 'cancelled')
    BEGIN
        DELETE FROM task_checkout_cleanup WHERE task_id = NEW.id AND resolved IS NOT NULL;
    END;";

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutCleanup {
    pub checkout: String,
    pub reason: String,
}

pub struct CleanupRecord {
    pub id: i64,
    pub opened_at: i64,
    pub finding: CheckoutCleanup,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum CleanupDisposition {
    Removed,
    Retained { location: String },
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum CleanupResolution {
    Automatic,
    Planner {
        actor: String,
        reason: String,
        disposition: CleanupDisposition,
    },
}

impl Store {
    /// Read this task's obligation and the time at which it opened.
    ///
    /// # Errors
    /// Returns an error if the journal cannot be read or decoded.
    pub fn checkout_cleanup(&self, id: &str) -> Result<Option<CleanupRecord>, StoreError> {
        let row = self
            .connection
            .query_row(
                "SELECT e.sequence, e.at, e.detail FROM task_checkout_cleanup c
             JOIN events e ON e.sequence = c.opened WHERE c.task_id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?)),
            )
            .optional()?;
        row.map(|(id, opened_at, detail)| {
            Ok(CleanupRecord {
                id,
                opened_at,
                finding: serde_json::from_str(&detail)?,
            })
        })
        .transpose()
    }

    /// Read the recorded resolution, including the planner's evidence.
    ///
    /// # Errors
    /// Returns an error if the journal cannot be read or decoded.
    pub fn checkout_cleanup_resolution(
        &self,
        id: &str,
    ) -> Result<Option<CleanupResolution>, StoreError> {
        self.connection
            .query_row(
                "SELECT e.detail FROM task_checkout_cleanup c
             JOIN events e ON e.sequence = c.resolved WHERE c.task_id = ?1",
                [id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|detail| Ok(serde_json::from_str(&detail)?))
            .transpose()
    }

    /// List the tasks with unresolved cleanup, independent of their planner or phase.
    ///
    /// # Errors
    /// Returns an error if the journal cannot be read.
    pub fn pending_checkout_cleanup(&self) -> Result<Vec<String>, StoreError> {
        let mut query = self.connection.prepare(
            "SELECT task_id FROM task_checkout_cleanup WHERE resolved IS NULL ORDER BY opened",
        )?;
        Ok(query
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    /// Journal retention once per cleanup obligation without changing the task phase or version.
    ///
    /// # Errors
    /// Returns an error if the obligation cannot be recorded.
    pub fn open_checkout_cleanup(
        &mut self,
        id: &str,
        cleanup: &CheckoutCleanup,
        at: u64,
    ) -> Result<bool, StoreError> {
        let tx = self.write_transaction()?;
        let opened = tx
            .query_row(
                "INSERT INTO events (task_id, at, kind, detail) SELECT ?1, ?2, ?3, ?4
             WHERE NOT EXISTS (SELECT 1 FROM task_checkout_cleanup WHERE task_id = ?1)
             RETURNING sequence",
                params![
                    id,
                    i64::try_from(at).unwrap_or(i64::MAX),
                    OPENED,
                    serde_json::to_string(cleanup)?
                ],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        if let Some(opened) = opened {
            tx.execute(
                "INSERT INTO task_checkout_cleanup (task_id, opened) VALUES (?1, ?2)",
                params![id, opened],
            )?;
        }
        tx.commit()?;
        Ok(opened.is_some())
    }

    /// Write the resolution and its history atomically, only for an open obligation.
    ///
    /// # Errors
    /// Returns an error if the resolution cannot be recorded.
    pub fn resolve_checkout_cleanup(
        &mut self,
        id: &str,
        opened: i64,
        resolution: &CleanupResolution,
        at: u64,
    ) -> Result<bool, StoreError> {
        let tx = self.write_transaction()?;
        if !tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM task_checkout_cleanup
                WHERE task_id = ?1 AND opened = ?2 AND resolved IS NULL)",
            params![id, opened],
            |row| row.get::<_, bool>(0),
        )? {
            return Ok(false);
        }
        let mut detail = serde_json::to_value(resolution)?;
        detail["obligationId"] = opened.into();
        append(
            &tx,
            id,
            &EventDraft {
                at: i64::try_from(at).unwrap_or(i64::MAX),
                kind: RESOLVED.into(),
                detail: detail.to_string(),
            },
        )?;
        tx.execute(
            "UPDATE task_checkout_cleanup SET resolved = ?2 WHERE task_id = ?1",
            params![id, tx.last_insert_rowid()],
        )?;
        tx.commit()?;
        Ok(true)
    }
}
