//! Task event journal writes, effect claims, history pages, and derived audit queries.

use nucleus_core::Head;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde_json::Value;

use crate::{Store, StoreError, board_state, decode_error};

/// The audit kind that keeps a terminal task's unprepared-child launch record.
pub const UNPREPARED_CHILD_LAUNCH: &str = "unprepared_child_launch";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct EventDraft {
    pub at: i64,
    pub kind: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Event {
    pub sequence: i64,
    pub content: EventDraft,
}

/// A committed fresh reviewer reservation that used the ordinary fallback.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CriticalReviewFallback {
    pub at_ms: u64,
    pub run_instance: String,
    pub worker_profile_id: String,
    pub reviewer_profile_id: String,
    pub reason: String,
}

impl Store {
    /// Append a task effect observation without changing the task version.
    ///
    /// # Errors
    /// Returns an error if the journal cannot be updated.
    pub fn record_task_effect(&mut self, id: &str, event: &EventDraft) -> Result<(), StoreError> {
        let tx = self.connection.transaction()?;
        append(&tx, id, event)?;
        tx.commit()?;
        Ok(())
    }

    /// Check whether the task journal contains this effect and detail.
    ///
    /// # Errors
    /// Returns an error if the journal cannot be read.
    pub fn task_effect_recorded(
        &self,
        id: &str,
        kind: &str,
        detail: &str,
    ) -> Result<bool, StoreError> {
        Ok(task_effect_recorded(
            &self.connection,
            id,
            kind,
            detail,
            None,
        )?)
    }

    /// Check whether the latest matching effect has not been reopened by a refusal.
    ///
    /// # Errors
    /// Returns an error if the journal cannot be read.
    pub fn task_effect_recorded_after(
        &self,
        id: &str,
        kind: &str,
        detail: &str,
        not_sent: &str,
    ) -> Result<bool, StoreError> {
        Ok(task_effect_recorded(
            &self.connection,
            id,
            kind,
            detail,
            Some(not_sent),
        )?)
    }

    /// Read the time of the latest matching task effect.
    ///
    /// # Errors
    /// Returns an error if the journal cannot be read.
    pub fn last_task_effect_at(
        &self,
        id: &str,
        kind: &str,
        detail: &str,
    ) -> Result<Option<i64>, StoreError> {
        Ok(self.connection.query_row(
            "SELECT at FROM events WHERE task_id = ?1 AND kind = ?2 AND detail = ?3 ORDER BY sequence DESC LIMIT 1",
            params![id, kind, detail], |row| row.get(0),
        ).optional()?)
    }

    /// Record a task effect once and return its journal sequence when newly inserted.
    ///
    /// # Errors
    /// Returns an error if the journal cannot be updated.
    pub fn claim_task_effect(
        &mut self,
        id: &str,
        event: &EventDraft,
        entered: bool,
    ) -> Result<Option<i64>, StoreError> {
        self.claim_task_effect_after(id, event, entered, None)
    }

    /// Record an effect again after a matching pre-wire refusal.
    /// # Errors
    /// Returns an error when the journal cannot be updated.
    pub fn claim_task_effect_after(
        &mut self,
        id: &str,
        event: &EventDraft,
        entered: bool,
        not_sent: Option<&str>,
    ) -> Result<Option<i64>, StoreError> {
        let tx = self.write_transaction()?;
        let recorded = task_effect_recorded(&tx, id, &event.kind, &event.detail, not_sent)?;
        let sequence = if recorded {
            None
        } else {
            append(&tx, id, event)?;
            let sequence = tx.last_insert_rowid();
            if entered {
                board_state::record(&tx, id, event.at)?;
            }
            Some(sequence)
        };
        tx.commit()?;
        Ok(sequence)
    }

    /// Read a page of display history, newest first.
    ///
    /// # Errors
    /// Returns an error if the database cannot read the history.
    pub fn history(
        &self,
        id: &str,
        before: Option<i64>,
        limit: u32,
    ) -> Result<Vec<Event>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT sequence, at, kind, detail FROM events\n             WHERE task_id = ?1 AND (?2 IS NULL OR sequence < ?2)\n             ORDER BY sequence DESC LIMIT ?3",
        )?;
        let rows = query.query_map(params![id, before, limit], event_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Read the fallback receipts written with fresh reviewer reservations.
    ///
    /// # Errors
    /// Returns an error if a stored receipt cannot be read.
    pub fn critical_review_fallbacks(
        &self,
        id: &str,
    ) -> Result<Vec<CriticalReviewFallback>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT detail -> '$.criticalReviewFallback' FROM events
             WHERE task_id = ?1 AND kind = 'run_reserved'
               AND json_type(CASE WHEN json_valid(detail) THEN detail END, '$.criticalReviewFallback') = 'object'
             ORDER BY sequence",
        )?;
        let receipts = query.query_map([id], |row| {
            serde_json::from_str(&row.get::<_, String>(0)?).map_err(|error| decode_error(0, error))
        })?;
        Ok(receipts.collect::<Result<_, _>>()?)
    }

    /// The (thread, run) pairs closeout has stopped for this task. A stop that was refused
    /// before it reached the host does not count, so a fresh attempt may follow.
    ///
    /// # Errors
    /// Returns an error if the journal cannot be read.
    pub fn role_leftover_stops(&self, id: &str) -> Result<Vec<(String, String)>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT json_extract(detail, '$.thread'), json_extract(detail, '$.run') FROM events e
             WHERE task_id = ?1 AND kind = 'role_leftover_stop' AND json_valid(detail)
               AND NOT EXISTS (SELECT 1 FROM events r WHERE r.task_id = e.task_id
                 AND r.kind = 'role_leftover_stop_refused' AND r.detail = e.detail
                 AND r.sequence > e.sequence)
             ORDER BY sequence",
        )?;
        let rows = query.query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Read the launch record of a terminal task's child that T3 may hold
    /// unprepared. It outlives the run that the stop settles.
    ///
    /// # Errors
    /// Returns an error if history cannot be read.
    pub fn unprepared_child_launch(&self, id: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .connection
            .prepare_cached(
                "SELECT detail FROM events WHERE task_id = ?1 AND kind = ?2
             ORDER BY sequence DESC LIMIT 1",
            )?
            .query_row(params![id, UNPREPARED_CHILD_LAUNCH], |row| row.get(0))
            .optional()?)
    }

    /// Read the latest shared-model notice from the reservation audit.
    ///
    /// # Errors
    /// Returns an error if history cannot be read.
    pub fn last_shared_model(&self, id: &str) -> Result<Option<String>, StoreError> {
        self.last_event_text(id, "$.sharedModel.message", Some("run_reserved"))
    }

    /// Read the lifecycle audit records in task order.
    ///
    /// # Errors
    /// Returns an error if the database cannot read the display history.
    pub fn lifecycle_events(&self, id: &str) -> Result<Vec<Event>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT sequence, at, kind, detail FROM events
             WHERE task_id = ?1 AND (
                kind IN ('host_send', 'reported', 'phase_transition', 'provider_limit')
                OR json_type(CASE WHEN json_valid(detail) THEN detail END, '$.presentation') = 'array'
             ) ORDER BY sequence",
        )?;
        let rows = query.query_map([id], event_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The latest merge commit recorded from an observed merge of this task.
    ///
    /// # Errors
    /// Returns an error if history cannot be read or holds an invalid commit.
    pub fn merge_commit(&self, id: &str) -> Result<Option<Head>, StoreError> {
        Ok(self
            .last_event_text(id, "$.mergeCommit", None)?
            .map(|commit| serde_json::from_value(Value::String(commit)))
            .transpose()?)
    }

    /// Whether the current Done transition used the no-PR closeout.
    ///
    /// # Errors
    /// Returns an error if the task history cannot be read.
    pub fn done_without_pr(&self, id: &str) -> Result<bool, StoreError> {
        Ok(self.connection.query_row(
            "SELECT coalesce((SELECT kind = 'done_without_pr' FROM events
             WHERE task_id = ?1 AND kind IN ('entered_done', 'done_without_pr')
             ORDER BY sequence DESC LIMIT 1), 0)",
            [id],
            |row| row.get(0),
        )?)
    }

    /// The latest authenticated work report's summary, including older display records.
    ///
    /// # Errors
    /// Returns an error if the task history cannot be read.
    pub fn last_worker_summary(&self, id: &str) -> Result<Option<String>, StoreError> {
        Ok(self.connection.query_row(
            "SELECT coalesce(json_extract(e.detail, '$.workerSummary'),
                             json_extract(record.value, '$.outcome.summary'))
             FROM events e, json_each(CASE WHEN json_valid(e.detail) THEN e.detail END, '$.presentation') record
             WHERE e.task_id = ?1 AND e.kind = 'reported'
             AND json_extract(record.value, '$.kind') = 'run_reported'
             AND json_extract(record.value, '$.outcome.kind') = 'work'
             ORDER BY e.sequence DESC LIMIT 1",
            [id],
            |row| row.get(0),
        ).optional()?.flatten())
    }

    /// The latest work report a worker delivered, as recorded in task history.
    ///
    /// # Errors
    /// Returns an error if the task history cannot be read.
    pub fn last_work_report(&self, id: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .connection
            .query_row(
                "SELECT workReport FROM (
                     SELECT CASE WHEN json_valid(detail) THEN json_extract(detail, '$.workReport') END AS workReport,
                            sequence
                     FROM events WHERE task_id = ?1 AND kind = 'reported'
                 ) WHERE workReport IS NOT NULL
                 ORDER BY sequence DESC LIMIT 1",
                [id],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// The latest work outcome in task history, from before whole work reports were
    /// kept: its reported pull request URL and summary. It records no head.
    ///
    /// # Errors
    /// Returns an error if the task history cannot be read.
    pub fn last_work_outcome(
        &self,
        id: &str,
    ) -> Result<Option<(String, Option<String>)>, StoreError> {
        Ok(self
            .connection
            .query_row(
                "SELECT json_extract(record.value, '$.outcome.url'),
                        coalesce(json_extract(e.detail, '$.workerSummary'),
                                 json_extract(record.value, '$.outcome.summary'))
                 FROM events e, json_each(CASE WHEN json_valid(e.detail) THEN e.detail END, '$.presentation') record
                 WHERE e.task_id = ?1 AND e.kind = 'reported'
                 AND json_extract(record.value, '$.kind') = 'run_reported'
                 AND json_extract(record.value, '$.outcome.kind') = 'work'
                 ORDER BY e.sequence DESC LIMIT 1",
                [id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .optional()?
            .and_then(|(url, summary)| url.map(|url| (url, summary))))
    }

    pub(crate) fn last_event_text(
        &self,
        id: &str,
        path: &str,
        kind: Option<&str>,
    ) -> Result<Option<String>, StoreError> {
        Ok(self
            .connection
            .prepare_cached(
                "SELECT json_extract(detail, ?2) FROM events
             WHERE task_id = ?1 AND (?3 IS NULL OR kind = ?3)
               AND json_type(CASE WHEN json_valid(detail) THEN detail END, ?2) = 'text'
             ORDER BY sequence DESC LIMIT 1",
            )?
            .query_row(params![id, path, kind], |row| row.get(0))
            .optional()?)
    }
}

fn event_from_row(row: &Row<'_>) -> rusqlite::Result<Event> {
    Ok(Event {
        sequence: row.get(0)?,
        content: EventDraft {
            at: row.get(1)?,
            kind: row.get(2)?,
            detail: row.get(3)?,
        },
    })
}

fn task_effect_recorded(
    connection: &Connection,
    id: &str,
    kind: &str,
    detail: &str,
    not_sent: Option<&str>,
) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT coalesce((SELECT kind = ?2 FROM events WHERE task_id = ?1
           AND kind IN (?2, ?4) AND detail = ?3 ORDER BY sequence DESC LIMIT 1), 0)",
        params![id, kind, detail, not_sent],
        |row| row.get(0),
    )
}

pub(crate) fn append(tx: &Transaction<'_>, id: &str, event: &EventDraft) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO events (task_id, at, kind, detail) VALUES (?1, ?2, ?3, ?4)",
        params![id, event.at, event.kind, event.detail],
    )?;
    Ok(())
}
