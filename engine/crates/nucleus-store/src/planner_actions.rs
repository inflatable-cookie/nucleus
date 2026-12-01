use rusqlite::{params, types::Type};
use serde::Serialize;
use serde_json::Value;

use crate::{Store, StoreError};

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS planner_actions (
    sequence INTEGER PRIMARY KEY, at INTEGER NOT NULL, actor TEXT NOT NULL,
    action TEXT NOT NULL, target TEXT NOT NULL, change TEXT NOT NULL, reason TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK (outcome IN
        ('pending','applied','refused','uncertain','incomplete','superseded')),
    result_revision TEXT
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
    /// The change was saved, but an effect it owes is still being retried.
    Incomplete,
    /// A later change replaced this one before its owed effect completed.
    Superseded,
}

impl ActionOutcome {
    const ALL: [Self; 6] = [
        Self::Pending,
        Self::Applied,
        Self::Refused,
        Self::Uncertain,
        Self::Incomplete,
        Self::Superseded,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Applied => "applied",
            Self::Refused => "refused",
            Self::Uncertain => "uncertain",
            Self::Incomplete => "incomplete",
            Self::Superseded => "superseded",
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
    /// The settings revision this action produces if it is saved. None when it
    /// cannot be saved, as with a stale request.
    pub result_revision: Option<&'a str>,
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
            "INSERT INTO planner_actions
                 (at, actor, action, target, change, reason, outcome, result_revision)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                i64::try_from(intent.at_ms).unwrap_or(i64::MAX),
                intent.actor,
                intent.action,
                intent.target,
                intent.change.to_string(),
                intent.reason,
                ActionOutcome::Pending.name(),
                intent.result_revision,
            ],
        )?;
        Ok(self.connection.last_insert_rowid())
    }

    /// Record the outcome of a pending action.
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

    /// Whether any record of this action still owes an effect.
    ///
    /// # Errors
    /// Returns an error if the records cannot be read.
    pub fn has_incomplete_planner_action(&self, action: &str) -> Result<bool, StoreError> {
        Ok(self.connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM planner_actions WHERE action = ?1 AND outcome = ?2)",
            params![action, ActionOutcome::Incomplete.name()],
            |row| row.get(0),
        )?)
    }

    /// Mark the newest record of this action incomplete when its outcome is
    /// lost or uncertain and `revision`, the stored settings, is what it
    /// produces. Its change was saved, so it can wait on the same effect.
    ///
    /// # Errors
    /// Returns an error if the record cannot be saved.
    pub fn resume_planner_action(&self, action: &str, revision: &str) -> Result<(), StoreError> {
        self.connection.execute(
            "UPDATE planner_actions SET outcome = ?3
             WHERE sequence = (SELECT max(sequence) FROM planner_actions WHERE action = ?1)
                 AND result_revision = ?2 AND outcome IN (?4, ?5)",
            params![
                action,
                revision,
                ActionOutcome::Incomplete.name(),
                ActionOutcome::Pending.name(),
                ActionOutcome::Uncertain.name(),
            ],
        )?;
        Ok(())
    }

    /// Give every incomplete record of this action its final outcome.
    ///
    /// # Errors
    /// Returns an error if the records cannot be saved.
    pub fn settle_planner_actions(
        &self,
        action: &str,
        outcome: ActionOutcome,
    ) -> Result<(), StoreError> {
        self.connection.execute(
            "UPDATE planner_actions SET outcome = ?3 WHERE action = ?1 AND outcome = ?2",
            params![action, ActionOutcome::Incomplete.name(), outcome.name()],
        )?;
        Ok(())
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
