use rusqlite::{params, types::Type};
use serde::Serialize;
use serde_json::Value;

use crate::{Store, StoreError};

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS planner_actions (
    sequence INTEGER PRIMARY KEY, at INTEGER NOT NULL, actor TEXT NOT NULL,
    action TEXT NOT NULL, target TEXT NOT NULL, change TEXT NOT NULL, reason TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK (outcome IN
        ('pending','applied','refused','uncertain','incomplete'))
) STRICT";

/// What became of a planner's action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionOutcome {
    /// Recorded before the change. It stays when no outcome could be recorded.
    Pending,
    Applied,
    /// Nothing changed.
    Refused,
    /// The change was published, but storage could not confirm it is durable.
    Uncertain,
    /// The change was saved, but its effect did not complete with the action.
    Incomplete,
}

impl ActionOutcome {
    const ALL: [Self; 5] = [
        Self::Pending,
        Self::Applied,
        Self::Refused,
        Self::Uncertain,
        Self::Incomplete,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Applied => "applied",
            Self::Refused => "refused",
            Self::Uncertain => "uncertain",
            Self::Incomplete => "incomplete",
        }
    }
}

/// An action a planner thread is about to take on the operator's instruction.
/// Every field is readable by any controller, so none may hold a secret.
pub struct PlannerActionIntent<'a> {
    pub actor: &'a str,
    /// The command, such as `dispatch.set`.
    pub action: &'a str,
    pub target: &'a str,
    /// The requested change.
    pub change: &'a Value,
    pub reason: &'a str,
    pub at_ms: u64,
}

/// The audit record of one planner action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannerAction {
    pub id: i64,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub change: Value,
    pub reason: String,
    pub at_ms: u64,
    pub outcome: ActionOutcome,
}

impl Store {
    /// Durably record a planner action as pending. Call this before its effect,
    /// so a change is never made without a record.
    ///
    /// # Errors
    /// Returns an error if the record cannot be saved.
    pub fn begin_planner_action(&self, intent: &PlannerActionIntent) -> Result<i64, StoreError> {
        self.connection.execute(
            "INSERT INTO planner_actions (at, actor, action, target, change, reason, outcome)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                i64::try_from(intent.at_ms).unwrap_or(i64::MAX),
                intent.actor,
                intent.action,
                intent.target,
                intent.change.to_string(),
                intent.reason,
                ActionOutcome::Pending.name(),
            ],
        )?;
        Ok(self.connection.last_insert_rowid())
    }

    /// Record the outcome of a pending action. A recorded outcome never changes.
    ///
    /// # Errors
    /// Returns an error if the action is not pending or cannot be saved.
    pub fn finish_planner_action(&self, id: i64, outcome: ActionOutcome) -> Result<(), StoreError> {
        let changed = self.connection.execute(
            "UPDATE planner_actions SET outcome = ?2 WHERE sequence = ?1 AND outcome = ?3",
            params![id, outcome.name(), ActionOutcome::Pending.name()],
        )?;
        crate::one_row(changed)
    }

    /// Find the newest applied or pending planner action matching the exact
    /// action, target and change payload.
    ///
    /// # Errors
    /// Returns an error if the records cannot be read.
    pub fn find_planner_action_intent(
        &self,
        action: &str,
        target: &str,
        change: &Value,
    ) -> Result<Option<(i64, ActionOutcome)>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT sequence, outcome FROM planner_actions
             WHERE action = ?1 AND target = ?2 AND change = ?3
               AND outcome IN ('applied', 'pending')
             ORDER BY sequence DESC
             LIMIT 1",
        )?;
        let mut rows = query.query(params![action, target, change.to_string()])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let id: i64 = row.get(0)?;
        let outcome_name: String = row.get(1)?;
        let outcome = ActionOutcome::ALL
            .into_iter()
            .find(|known| known.name() == outcome_name)
            .ok_or_else(|| rusqlite::Error::InvalidColumnType(1, outcome_name, Type::Text))?;
        Ok(Some((id, outcome)))
    }

    /// Whether the task's durable event log records a mutation committed by the
    /// exact `planner_actions` sequence ID.
    ///
    /// # Errors
    /// Returns an error if the events cannot be read.
    pub fn task_has_planner_action_event(
        &self,
        task_id: &str,
        action_id: i64,
    ) -> Result<bool, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT 1 FROM events
             WHERE task_id = ?1
               AND json_valid(detail)
               AND json_extract(detail, '$.plannerActionId') = ?2
             LIMIT 1",
        )?;
        Ok(query.exists(params![task_id, action_id])?)
    }

    /// Read the newest planner actions, newest first.
    ///
    /// # Errors
    /// Returns an error if the records cannot be read.
    pub fn planner_actions(&self, limit: u32) -> Result<Vec<PlannerAction>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT sequence, at, actor, action, target, change, reason, outcome
             FROM planner_actions ORDER BY sequence DESC LIMIT ?1",
        )?;
        let actions = query.query_map([limit], |row| {
            let change = serde_json::from_str(&row.get::<_, String>(5)?).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(5, Type::Text, Box::new(error))
            })?;
            let outcome = row.get::<_, String>(7)?;
            Ok(PlannerAction {
                id: row.get(0)?,
                at_ms: u64::try_from(row.get::<_, i64>(1)?).unwrap_or_default(),
                actor: row.get(2)?,
                action: row.get(3)?,
                target: row.get(4)?,
                change,
                reason: row.get(6)?,
                outcome: ActionOutcome::ALL
                    .into_iter()
                    .find(|known| known.name() == outcome)
                    .ok_or(rusqlite::Error::InvalidColumnType(
                        7,
                        outcome.clone(),
                        Type::Text,
                    ))?,
            })
        })?;
        Ok(actions.collect::<Result<_, _>>()?)
    }
}
