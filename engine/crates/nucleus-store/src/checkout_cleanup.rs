use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use std::time::SystemTime;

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
    pub finding: CheckoutCleanup,
    pub object: Option<CheckoutObject>,
}

/// The directory identity survives edits, renames and remounts. Birth time
/// distinguishes a later allocation which reused its inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutObject {
    pub inode: u64,
    pub created: SystemTime,
}

#[derive(Serialize, Deserialize)]
struct CleanupOpening {
    #[serde(flatten)]
    finding: CheckoutCleanup,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    object: Option<CheckoutObject>,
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
    Operator {
        actor: String,
        reason: String,
        disposition: CleanupDisposition,
    },
}

impl Store {
    /// Read this task's obligation and any directory identity recorded at opening.
    ///
    /// # Errors
    /// Returns an error if the journal cannot be read or decoded.
    pub fn checkout_cleanup(&self, id: &str) -> Result<Option<CleanupRecord>, StoreError> {
        let row = self
            .connection
            .query_row(
                "SELECT e.sequence, e.detail FROM task_checkout_cleanup c
             JOIN events e ON e.sequence = c.opened WHERE c.task_id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        row.map(|(id, detail)| {
            let CleanupOpening { finding, object } = serde_json::from_str(&detail)?;
            Ok(CleanupRecord {
                id,
                finding,
                object,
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

    /// Check whether trash still carries the only proof for an open obligation.
    ///
    /// # Errors
    /// Returns an error if the journal cannot be read.
    pub fn checkout_cleanup_pending(&self, opened: i64) -> Result<bool, StoreError> {
        Ok(self.connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM task_checkout_cleanup
                WHERE opened = ?1 AND resolved IS NULL)",
            [opened],
            |row| row.get(0),
        )?)
    }

    /// Return the Unix ms timestamp at which a task reached Done or Cancelled
    /// when it has no active run and no open checkout cleanup obligation.
    ///
    /// # Errors
    /// Returns an error if the journal cannot be read.
    pub fn run_scratch_reclaimable_since(&self, id: &str) -> Result<Option<u64>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT coalesce(
                (SELECT since_ms FROM task_board_state WHERE task_id = t.id),
                (SELECT MAX(at) FROM events WHERE task_id = t.id)
             )
             FROM tasks t
             WHERE t.id = ?1
               AND t.phase IN ('done', 'cancelled')
               AND t.run IS NULL
               AND NOT EXISTS (
                   SELECT 1 FROM task_checkout_cleanup c
                   WHERE c.task_id = t.id AND c.resolved IS NULL
               )",
        )?;
        let value: Option<Option<i64>> = query.query_row([id], |row| row.get(0)).optional()?;
        Ok(value.flatten().and_then(|ms| u64::try_from(ms).ok()))
    }

    /// Journal retention once per cleanup obligation without changing the task phase or version.
    ///
    /// # Errors
    /// Returns an error if the obligation cannot be recorded.
    pub fn open_checkout_cleanup(
        &mut self,
        id: &str,
        finding: CheckoutCleanup,
        object: Option<CheckoutObject>,
        at: u64,
    ) -> Result<bool, StoreError> {
        let tx = self.write_transaction()?;
        let opened = open(
            &tx,
            id,
            &CleanupOpening { finding, object },
            i64::try_from(at).unwrap_or(i64::MAX),
        )?;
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

pub(super) fn bind_close(
    tx: &Transaction<'_>,
    id: &str,
    finding: CheckoutCleanup,
    object: CheckoutObject,
    event: &EventDraft,
) -> Result<EventDraft, StoreError> {
    let opening = CleanupOpening {
        finding,
        object: Some(object),
    };
    let obligation = if let Some(opened) = open(tx, id, &opening, event.at)? {
        opened
    } else {
        let (opened, detail): (i64, String) = tx.query_row(
            "SELECT e.sequence, e.detail FROM task_checkout_cleanup c
             JOIN events e ON e.sequence = c.opened
             WHERE c.task_id = ?1 AND c.resolved IS NULL
               AND NOT EXISTS (SELECT 1 FROM events WHERE task_id = ?1 AND kind = 'project_removed')",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?.ok_or(StoreError::StaleTask)?;
        let prior: CleanupOpening = serde_json::from_str(&detail)?;
        if prior.object != opening.object || prior.finding.checkout != opening.finding.checkout {
            return Err(StoreError::StaleTask);
        }
        opened
    };
    let mut audit = event.clone();
    let mut detail: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&event.detail)?;
    detail.insert("cleanupObligationId".into(), obligation.into());
    audit.detail = serde_json::Value::Object(detail).to_string();
    Ok(audit)
}

fn open(
    tx: &Transaction<'_>,
    id: &str,
    opening: &CleanupOpening,
    at: i64,
) -> Result<Option<i64>, StoreError> {
    let opened = tx
        .query_row(
            "INSERT INTO events (task_id, at, kind, detail) SELECT ?1, ?2, ?3, ?4
             WHERE NOT EXISTS (SELECT 1 FROM task_checkout_cleanup WHERE task_id = ?1)
               AND NOT EXISTS (SELECT 1 FROM events WHERE task_id = ?1 AND kind = 'project_removed')
             RETURNING sequence",
            params![id, at, OPENED, serde_json::to_string(opening)?],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    if let Some(opened) = opened {
        tx.execute(
            "INSERT INTO task_checkout_cleanup (task_id, opened) VALUES (?1, ?2)",
            params![id, opened],
        )?;
    }
    Ok(opened)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_openings_read_legacy_directory_identity_after_a_remount() {
        let object = CheckoutObject {
            inode: 1234,
            created: SystemTime::UNIX_EPOCH,
        };
        let mut opening = serde_json::to_value(CleanupOpening {
            finding: CheckoutCleanup {
                checkout: "/fixture/checkout".into(),
                reason: "Retained changes".into(),
            },
            object: Some(object),
        })
        .unwrap();
        assert!(opening["object"].get("device").is_none());
        opening["object"]["device"] = 41_u64.into();
        let legacy: CleanupOpening = serde_json::from_value(opening).unwrap();
        assert_eq!(legacy.object, Some(object));
    }
}
