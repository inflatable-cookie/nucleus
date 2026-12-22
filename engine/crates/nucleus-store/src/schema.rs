//! Database opening, schema initialization, migrations, and pre-upgrade backups.

use std::{path::Path, time::Duration};

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use crate::{
    EngineStorage, StorageDirectory, StorageError, Store, StoreError, allowance, board_state,
    checkout_cleanup, checkout_path, dependencies, idle, inbox, mcp_tokens, numbers,
    parent_delivery, planner_actions, planning, project_events, task_rows, tells, titles, usage,
};

pub(crate) const APPLICATION_ID: i32 = i32::from_be_bytes(*b"N070");
/// The newest database schema this build reads. It upgrades older ones on open.
pub const SCHEMA_VERSION: i32 = 37;
/// The oldest schema this engine upgrades (Spec 070 ruling 59).
pub(crate) const OLDEST_UPGRADABLE_SCHEMA: i32 = 14;
const TASK_SCHEMA: &str = include_str!("tasks.sql");
pub(crate) const DATABASE_FILE: &str = "engine.sqlite";
const LEGACY_PROJECT_IMPORT_JOURNAL: &str = "
CREATE TABLE IF NOT EXISTS legacy_project_import (
  singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
  pending TEXT CHECK (json_valid(pending))
) STRICT";
const OCCUPIED_SLOTS_INDEX: &str = "CREATE INDEX occupied_launch_slots ON tasks (id)
  WHERE json_extract(run, '$.last_send_at_ms') IS NOT NULL";
const ACP_SESSIONS: &str = "CREATE TABLE acp_sessions (
  task_id TEXT PRIMARY KEY REFERENCES tasks(id),
  reader BLOB NOT NULL CHECK (length(reader) = 32),
  writer BLOB CHECK (length(writer) = 32),
  controller BLOB NOT NULL CHECK (length(controller) = 32),
  controller_thread TEXT
) STRICT";

/// The schema version of the engine database in `storage`, read without
/// writing or upgrading it. `None` means no database exists yet.
///
/// # Errors
/// Returns an error if an existing database cannot be read.
pub fn database_schema_version(storage: &EngineStorage) -> Result<Option<i32>, StoreError> {
    let path = storage.database().path().join(DATABASE_FILE);
    if !path.try_exists().map_err(StorageError::from)? {
        return Ok(None);
    }
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::from_secs(5))?;
    Ok(Some(connection.pragma_query_value(
        None,
        "user_version",
        |row| row.get(0),
    )?))
}

impl Store {
    /// Open `engine.sqlite` under the engine's verified database root.
    ///
    /// # Errors
    /// Returns an error if storage is inaccessible or the file belongs to
    /// another application or schema version.
    pub fn open(storage: &EngineStorage) -> Result<Self, StoreError> {
        let directory = storage.database();
        directory.ensure()?;
        let path = directory.path().join(DATABASE_FILE);
        let mut connection = Self::connect_database(&path, OpenFlags::SQLITE_OPEN_CREATE)?;
        if connection.pragma_query_value(None, "page_count", |row| row.get::<_, i64>(0))? == 0 {
            connection.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        }
        // Schema upgrades may rebuild a table referenced by existing rows.
        connection.pragma_update(None, "foreign_keys", false)?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::prepare_schema(&tx, &path, storage.backup())?;
        tx.execute_batch(checkout_cleanup::SCHEMA)?;
        let pending_project_import = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM legacy_project_import WHERE pending IS NOT NULL)",
            [],
            |row| row.get::<_, bool>(0),
        )?;
        if pending_project_import {
            return Err(StoreError::ProjectImportPending);
        }
        tx.commit()?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "foreign_keys", true)?;
        Ok(Self {
            connection,
            plan_steps: std::cell::RefCell::new(std::collections::HashMap::new()),
        })
    }

    pub(crate) fn connect_database(
        path: &Path,
        flags: OpenFlags,
    ) -> Result<Connection, StoreError> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW | flags,
        )?;
        connection.busy_timeout(Duration::from_secs(5))?;
        if nucleus_core::durability::is_fsync_elided() {
            connection.pragma_update(None, "synchronous", "OFF")?;
        }
        Ok(connection)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "keep schema setup in one transaction"
    )]
    fn prepare_schema(
        tx: &Transaction<'_>,
        path: &Path,
        backup: &StorageDirectory,
    ) -> Result<(), StoreError> {
        let application = tx.pragma_query_value(None, "application_id", |row| row.get(0))?;
        let version = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        match (application, version) {
            (0, 0)
                if tx.query_row("SELECT count(*) FROM sqlite_schema", [], |row| {
                    row.get::<_, i64>(0)
                })? == 0 =>
            {
                tx.execute_batch(TASK_SCHEMA)?;
                tx.execute_batch(include_str!("batch.sql"))?;
                tx.execute_batch(include_str!("batch_execution.sql"))?;
                tx.execute_batch(include_str!("schema.sql"))?;
                tx.execute(OCCUPIED_SLOTS_INDEX, [])?;
                tx.execute(ACP_SESSIONS, [])?;
                tx.execute_batch(usage::SCHEMA)?;
                tx.execute(inbox::SCHEMA, [])?;
                tx.execute(titles::SCHEMA, [])?;
                tx.execute_batch(planning::SCHEMA)?;
                tx.execute_batch(planning::RUNWAY_SCHEMA)?;
                tx.execute_batch(planning::RUNWAY_LOOP_SCHEMA)?;
                tx.execute_batch(planning::MILESTONE_ROW_SCHEMA)?;
                tx.execute_batch(planning::MILESTONE_SCHEMA)?;
                tx.execute_batch(include_str!("planning/milestone_indexes.sql"))?;
                tx.execute_batch(numbers::SCHEMA)?;
                tx.execute_batch(include_str!("parent_delivery.sql"))?;
                tx.pragma_update(None, "application_id", APPLICATION_ID)?;
            }
            (APPLICATION_ID, SCHEMA_VERSION) => {}
            (APPLICATION_ID, OLDEST_UPGRADABLE_SCHEMA..SCHEMA_VERSION) => {
                Self::backup_before_upgrade(path, backup, version)?;
                if version < 32 {
                    Self::upgrade_to_v32(tx, version)?;
                }
            }
            (APPLICATION_ID, 1..OLDEST_UPGRADABLE_SCHEMA) => {
                return Err(StoreError::SchemaTooOld { version });
            }
            _ => {
                return Err(StoreError::Incompatible {
                    application,
                    version,
                });
            }
        }
        tx.execute_batch(mcp_tokens::SCHEMA)?;
        // This independent table is additive to every supported task schema.
        tx.execute(usage::PAUSES, [])?;
        tx.execute(LEGACY_PROJECT_IMPORT_JOURNAL, [])?;
        tx.execute(titles::INBOX_SCHEMA, [])?;
        task_rows::prepare(tx)?;
        tx.execute(inbox::COMMAND_RECEIPTS, [])?;
        tx.execute_batch(allowance::SCHEMA)?;
        tx.execute(planning::decisions::USAGE_PERMISSION_INDEX, [])?;
        tx.execute_batch(tells::SCHEMA)?;
        tx.execute_batch(planning::RUN_PAPERCUT_SCHEMA)?;
        tx.execute_batch(dependencies::SCHEMA)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS completion_notices (
            task_id TEXT NOT NULL REFERENCES tasks(id),
            recipient TEXT NOT NULL,
            retry INTEGER CHECK (retry IN (0,1)),
            PRIMARY KEY (task_id, recipient)
        ) STRICT;
        CREATE INDEX IF NOT EXISTS pending_completion_notices ON completion_notices(task_id, recipient) WHERE retry IS NOT NULL;
        CREATE TABLE IF NOT EXISTS task_watchers (
            task_id TEXT NOT NULL REFERENCES tasks(id),
            thread TEXT NOT NULL,
            added_at_ms INTEGER NOT NULL,
            PRIMARY KEY (task_id, thread)
        ) STRICT;",
        )?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS housekeeping_runs (
            name TEXT PRIMARY KEY, started_ms INTEGER NOT NULL, next_batch_ms INTEGER
        ) STRICT;
        CREATE TABLE IF NOT EXISTS thread_prune_refusals (
            thread TEXT NOT NULL, archived_ms INTEGER NOT NULL, attempts INTEGER NOT NULL,
            PRIMARY KEY (thread, archived_ms)
        ) STRICT;
        CREATE TABLE IF NOT EXISTS thread_prune_attempts (
            thread TEXT PRIMARY KEY, archived_ms INTEGER NOT NULL, attempts INTEGER NOT NULL
        ) STRICT;",
        )?;
        tx.execute(board_state::SCHEMA, [])?;
        tx.execute_batch(idle::SCHEMA)?;
        tx.execute_batch(project_events::SCHEMA)?;
        tx.execute(planner_actions::SCHEMA, [])?;
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('tasks') WHERE name='archive_settled')",
            [],
            |row| row.get::<_, bool>(0),
        )? {
            // Older snapshots have no receipt for both thread and checkout settlement.
            tx.execute_batch(
                "ALTER TABLE tasks ADD COLUMN archive_settled INTEGER NOT NULL DEFAULT 0
                    CHECK (archive_settled IN (0, 1));
                 UPDATE tasks SET archive_settled = 1
                    WHERE id IN (SELECT task_id FROM events WHERE kind = 'project_removed');
                 CREATE INDEX pending_terminal_archive ON tasks(id) WHERE archive_settled = 0
                    AND phase IN ('done','cancelled') AND run IS NULL AND hold IS NULL;
                 CREATE TRIGGER terminal_archive_changed AFTER UPDATE OF version ON tasks
                    WHEN NEW.archive_settled = 1 AND NEW.phase IN ('done','cancelled')
                    AND NOT EXISTS (SELECT 1 FROM events WHERE task_id = NEW.id AND kind = 'project_removed')
                 BEGIN
                    UPDATE tasks SET archive_settled = 0 WHERE id = NEW.id;
                 END;
                 CREATE TRIGGER terminal_archive_project_removed AFTER INSERT ON events
                    WHEN NEW.kind = 'project_removed'
                 BEGIN
                    UPDATE tasks SET archive_settled = 1 WHERE id = NEW.task_id;
                 END;",
            )?;
        }
        if version < 33 {
            tx.execute_batch(include_str!("scheduler_indexes.sql"))?;
        }
        if version < 34 {
            tx.execute_batch(include_str!("dispatch_recency.sql"))?;
        }
        if version < 35 {
            parent_delivery::drop_holds(tx)?;
        }
        if (OLDEST_UPGRADABLE_SCHEMA..36).contains(&version) {
            upgrade_milestones_v36(tx)?;
        }
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('tasks') WHERE name='checkout_path')",
            [],
            |row| row.get::<_, bool>(0),
        )? {
            tx.execute("ALTER TABLE tasks ADD COLUMN checkout_path TEXT", [])?;
        }
        tx.execute_batch(checkout_path::INDEXES)?;
        if version < SCHEMA_VERSION {
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        Ok(())
    }

    fn upgrade_to_v32(tx: &Transaction<'_>, version: i32) -> Result<(), StoreError> {
        // Schema 15 keys completion notices by recipient.
        if version < 15 {
            tx.execute_batch(
                "CREATE TABLE completion_notices_v15 (
                    task_id TEXT NOT NULL REFERENCES tasks(id),
                    recipient TEXT NOT NULL,
                    retry INTEGER CHECK (retry IN (0,1)),
                    PRIMARY KEY (task_id, recipient)
                ) STRICT;
                INSERT INTO completion_notices_v15 (task_id, recipient, retry)
                SELECT task_id, '', retry FROM completion_notices;
                DROP TABLE completion_notices;
                ALTER TABLE completion_notices_v15 RENAME TO completion_notices;",
            )?;
        }
        if version < 19 {
            tx.execute_batch(include_str!("batch.sql"))?;
        }
        if version < 20 {
            tx.execute_batch(include_str!("batch_execution.sql"))?;
        }
        if version < 21 {
            tx.execute_batch(planning::SEQUENCE_SCHEMA)?;
            tx.execute_batch(planning::SEQUENCE_STEPS_SCHEMA)?;
        } else if version < 25 {
            planning::upgrade_sequence_steps_v25(tx)?;
        }
        if version < 22 {
            tx.execute_batch(planning::SEQUENCE_EXECUTION_SCHEMA)?;
        }
        if version < 23 {
            tx.execute_batch(
                &include_str!("schema_v31_milestones.sql").replace("milestones_v31", "milestones"),
            )?;
            tx.execute_batch(include_str!("schema_v23_milestones.sql"))?;
        } else if version < 24 {
            tx.execute_batch(include_str!("schema_v24_milestones.sql"))?;
        }
        if version < 16 {
            parent_delivery::migrate(tx)?;
        }
        if version == 26 {
            tx.execute_batch(
                "ALTER TABLE lane_runway_history ADD COLUMN relayed TEXT;
                 ALTER TABLE task_runway_links RENAME TO task_runway_links_v26;
                 DROP INDEX task_runway_links_phase;",
            )?;
        }
        if version >= 26 {
            tx.execute_batch(
                "ALTER TABLE lane_runway_items RENAME TO lane_runway_items_v31;
                 DROP INDEX lane_runway_one_current;",
            )?;
        }
        tx.execute_batch(planning::RUNWAY_SCHEMA)?;
        if version < 26 {
            tx.execute_batch(planning::RUNWAY_MIGRATION)?;
        } else {
            tx.execute_batch(include_str!("planning/runway_v32.sql"))?;
        }
        if version == 26 {
            tx.execute_batch(
                "INSERT INTO task_runway_links SELECT * FROM task_runway_links_v26;
                 DROP TABLE task_runway_links_v26;",
            )?;
        }
        tx.execute_batch(planning::RUNWAY_LOOP_SCHEMA)?;
        if version < 29 {
            // Rebuild the lane wake view from the runway tables alone.
            tx.execute_batch(planning::RETIRE_SCHEMA)?;
            tx.execute_batch(planning::RUNWAY_LOOP_SCHEMA)?;
        }
        if (23..31).contains(&version) {
            upgrade_milestone_schema_v31(tx)?;
        }
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('acp_sessions') WHERE name='controller_thread')",
            [],
            |row| row.get::<_, bool>(0),
        )? {
            tx.execute("ALTER TABLE acp_sessions ADD COLUMN controller_thread TEXT", [])?;
        }
        Ok(())
    }

    fn backup_before_upgrade(
        path: &Path,
        directory: &StorageDirectory,
        version: i32,
    ) -> Result<(), StoreError> {
        let backup = Self::verified_copy(
            path,
            directory,
            version,
            &format!(".engine-before-v{version}-"),
            "quick_check",
        )?;
        let name = backup.path().file_name().and_then(|name| name.to_str());
        let published = directory.path().join(
            name.and_then(|name| name.strip_prefix('.'))
                .ok_or(StoreError::UpgradeBackup)?,
        );
        backup
            .persist_noclobber(published)
            .map_err(|error| StorageError::from(error.error))?;
        std::fs::File::open(directory.path())
            .and_then(|root| nucleus_core::durability::sync_all(&root))
            .map_err(StorageError::from)?;
        Ok(())
    }

    pub(crate) fn verified_copy(
        path: &Path,
        directory: &StorageDirectory,
        version: i32,
        prefix: &str,
        check: &str,
    ) -> Result<tempfile::NamedTempFile, StoreError> {
        directory.ensure()?;
        let backup = tempfile::Builder::new()
            .prefix(prefix)
            .suffix(".sqlite")
            .tempfile_in(directory.path())
            .map_err(StorageError::from)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let source = Connection::open_with_flags(path, flags)?;
        source.execute_batch("BEGIN")?;
        {
            let mut output = Connection::open_with_flags(
                backup.path(),
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            if nucleus_core::durability::is_fsync_elided() {
                output.pragma_update(None, "synchronous", "OFF")?;
            }
            rusqlite::backup::Backup::new(&source, &mut output)?.run_to_completion(
                256,
                Duration::from_millis(10),
                None,
            )?;
            output.pragma_update(None, "journal_mode", "DELETE")?;
        }
        let copy = Connection::open_with_flags(backup.path(), flags)?;
        if copy.pragma_query_value(None, "application_id", |row| row.get::<_, i32>(0))?
            != APPLICATION_ID
            || copy.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))? != version
            || copy.pragma_query_value(None, check, |row| row.get::<_, String>(0))? != "ok"
        {
            return Err(StoreError::UpgradeBackup);
        }
        nucleus_core::durability::sync_all(backup.as_file()).map_err(StorageError::from)?;
        Ok(backup)
    }
}

fn upgrade_milestone_schema_v31(tx: &Transaction<'_>) -> Result<(), StoreError> {
    // Store::open disables foreign keys while upgrading. Child tables keep their
    // references to milestones, along with memberships, attempts and receipts.
    tx.execute_batch(include_str!("schema_v31_milestones.sql"))?;
    tx.execute_batch(
        "INSERT INTO milestones_v31
         SELECT project_id, id, revision, title, scope, target_kind, report_lane_key,
                CASE status WHEN 'draft' THEN 'open' ELSE status END,
                outcome, actor, created_at, updated_at, settled_at
         FROM milestones;
         DROP TABLE milestones;
         ALTER TABLE milestones_v31 RENAME TO milestones;
         UPDATE milestone_write_receipts
         SET response_json = json_set(response_json, '$.status', 'open', '$.waitingState', 'open_members')
         WHERE json_extract(response_json, '$.status') = 'draft';",
    )?;
    Ok(())
}

fn upgrade_milestones_v36(tx: &Transaction<'_>) -> Result<(), StoreError> {
    // Foreign keys are disabled during upgrades. Memberships keep their reference
    // to the replacement table under its original name.
    tx.execute_batch(&planning::MILESTONE_ROW_SCHEMA.replace("milestones (", "milestones_v36 ("))?;
    tx.execute_batch(include_str!("schema_v36_milestones.sql"))?;
    tx.execute_batch(include_str!("planning/milestone_indexes.sql"))?;
    Ok(())
}
