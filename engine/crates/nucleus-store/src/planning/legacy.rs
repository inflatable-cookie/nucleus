//! Spec 074 tables, kept only so databases older than schema 26 can upgrade
//! through the runway migration. Schema 29 drops them.

use rusqlite::Transaction;

use crate::StoreError;

pub(crate) const SEQUENCE_SCHEMA: &str = include_str!("legacy/sequence.sql");
pub(crate) const SEQUENCE_STEPS_SCHEMA: &str = include_str!("legacy/sequence_steps.sql");
pub(crate) const SEQUENCE_EXECUTION_SCHEMA: &str = include_str!("legacy/sequence_execution.sql");
pub(crate) const RETIRE_SCHEMA: &str = include_str!("legacy/retire.sql");

pub(crate) fn upgrade_sequence_steps_v25(tx: &Transaction<'_>) -> Result<(), StoreError> {
    // Keep dependent constraints and the membership trigger pointing at lane_steps.
    tx.pragma_update(None, "legacy_alter_table", true)?;
    tx.execute("ALTER TABLE lane_steps RENAME TO lane_steps_v24", [])?;
    tx.execute_batch(SEQUENCE_STEPS_SCHEMA)?;
    tx.execute_batch(
        "INSERT INTO lane_steps (id,project_id,lane_key,revision,position,type,kind,title,instructions,status,created_at,updated_at)
         SELECT id,project_id,lane_key,revision,position,type,kind,title,instructions,status,created_at,updated_at
         FROM lane_steps_v24;
         DROP TABLE lane_steps_v24;",
    )?;
    tx.pragma_update(None, "legacy_alter_table", false)?;
    Ok(())
}
