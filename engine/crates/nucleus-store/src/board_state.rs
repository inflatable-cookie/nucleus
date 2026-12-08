use nucleus_core::Identity;
use rusqlite::{Connection, params};

use crate::{PAPERCUT_TITLE, PUBLIC_NUMBER, Store, StoreError, TASK_COLUMNS};

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS task_board_state (
    task_id TEXT PRIMARY KEY REFERENCES tasks(id),
    since_ms INTEGER NOT NULL CHECK (since_ms >= 0)
) STRICT";

/// One board task's listing identity and revision, read before its snapshot is
/// decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardHead {
    pub identity: Identity,
    pub version: i64,
    pub number: Option<i64>,
    pub papercut_title: Option<String>,
    /// Latest journal sequence for the task.
    pub journal: i64,
    /// Board-state entry time, which changes without a journal event.
    pub board_since: Option<i64>,
}

impl Store {
    /// Read every board task's identity and revision in one indexed pass.
    ///
    /// A caller can apply its own scope and reuse a card it already holds from
    /// this head alone, so it decodes only the snapshots it still needs.
    ///
    /// # Errors
    /// Returns an error if a head cannot be read.
    pub fn card_heads(&self) -> Result<Vec<CardHead>, StoreError> {
        let mut query = self.connection.prepare_cached(&format!(
            "SELECT {TASK_COLUMNS}, version, {PUBLIC_NUMBER}, {PAPERCUT_TITLE},
                    coalesce((SELECT MAX(sequence) FROM events WHERE task_id = tasks.id), 0) AS journal,
                    b.since_ms AS board_since
             FROM tasks LEFT JOIN task_board_state b ON b.task_id = tasks.id
             WHERE tasks.id NOT IN (SELECT execution_id FROM batch_executions)
             ORDER BY tasks.id"
        ))?;
        let rows = query.query_map([], |row| {
            Ok(CardHead {
                identity: serde_json::from_value(crate::identity_columns(row)?)
                    .map_err(|error| crate::decode_error(0, error))?,
                version: row.get("version")?,
                number: row.get("public_number")?,
                papercut_title: row.get("papercut_title")?,
                journal: row.get("journal")?,
                board_since: row.get("board_since")?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Read state entry, admission and latest work event times for the board.
    ///
    /// # Errors
    /// Returns an error if the timestamps cannot be read.
    pub fn board_times(&self, id: &str) -> Result<BoardTimes, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT (SELECT since_ms FROM task_board_state WHERE task_id = ?1),
                    (SELECT at FROM events WHERE task_id = ?1 ORDER BY sequence LIMIT 1),
                    (SELECT at FROM events WHERE task_id = ?1
                       AND kind NOT IN (
                         'question_delivery', 'operator_decline_notified', 'provider_limit',
                         'delegated_parent_ended', 'paused_reservation_released',
                         'host_send_not_sent', 'report_ready_planner_unavailable',
                         'role_threads_archived', 'role_archive_progress', 'project_removed'
                       )
                       AND kind NOT GLOB 'closed_checkout_*'
                       AND kind NOT GLOB 'host_observation_*'
                       AND kind NOT GLOB 'native_row_*'
                       AND kind NOT GLOB 'native_turn_*'
                       AND kind NOT GLOB '*_observed'
                       AND kind NOT GLOB '*_notice_*'
                       AND kind NOT GLOB 'acp_row_refresh_*'
                       AND kind NOT GLOB '*wait_*'
                       AND kind NOT GLOB '*prune*'
                       AND kind NOT GLOB '*title_*'
                       AND kind NOT GLOB '*snooze*'
                       AND kind NOT GLOB 'telemetry_*'
                     ORDER BY sequence DESC LIMIT 1)",
        )?;
        Ok(query.query_row([id], |row| {
            let time = |column| {
                row.get::<_, Option<i64>>(column)
                    .map(|value| value.and_then(|value| u64::try_from(value).ok()))
            };
            Ok(BoardTimes {
                since: time(0)?,
                admitted: time(1)?,
                latest_event: time(2)?,
            })
        })?)
    }

    /// Record the time of a scheduler transition without changing task version.
    ///
    /// # Errors
    /// Returns an error if the timestamp cannot be written.
    pub fn record_board_entry(&self, id: &str, at: i64) -> Result<(), StoreError> {
        record(&self.connection, id, at)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct BoardTimes {
    pub since: Option<u64>,
    pub admitted: Option<u64>,
    pub latest_event: Option<u64>,
}

pub(super) fn record(connection: &Connection, id: &str, at: i64) -> Result<(), StoreError> {
    connection
        .prepare_cached(
            "INSERT INTO task_board_state (task_id, since_ms) VALUES (?1, ?2)
         ON CONFLICT(task_id) DO UPDATE SET since_ms = excluded.since_ms",
        )?
        .execute(params![id, at])?;
    Ok(())
}
