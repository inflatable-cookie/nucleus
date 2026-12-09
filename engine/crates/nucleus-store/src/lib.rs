//! The Rust engine's independent `SQLite` database.

mod allowance;
mod backups;
mod barge;
pub mod batch;
mod board_state;
pub use board_state::{BoardTimes, CardHead};
mod check_rerun;
mod checkout_cleanup;
pub use checkout_cleanup::{
    CheckoutCleanup, CheckoutObject, CleanupDisposition, CleanupRecord, CleanupResolution,
};
mod dependencies;
mod github_accounts;
mod inbox;
mod mcp_tokens;
mod merge_attempt;
pub use mcp_tokens::{CreatedMcpToken, McpToken};
mod numbers;
mod parent_delivery;
mod planner_actions;
pub mod planning;
mod project_events;
mod review_publication;
mod settings;
mod settings_decode;
mod settings_domains;
mod task_rows;
mod tells;
mod titles;
mod usage;
mod volume;

use std::{collections::BTreeMap, path::Path, time::Duration};

use nucleus_core::{
    Head, Identity, Phase, QueuePriority, Role, Task,
    profiles::{BriefPolicy, RotationCounts, Slots, TaskWeight},
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior, named_params,
    params,
};
use serde_json::{Value, json};

pub use allowance::{Allowance, AllowanceExtension, AllowanceObservation, AllowanceView};
pub use check_rerun::{
    CheckRerunBinding, CheckRerunBlock, CheckRerunClaim, CheckRerunRecord, MAX_PRE_START_RERUNS,
    RERUN_SPACING_MS,
};
pub use dependencies::{
    Dependencies, DependencyClock, DependencyEdit, PrerequisiteRelease, PrerequisiteWait,
};
pub use github_accounts::{GITHUB_HOST, GitHubAccount, GitHubAccountSettings};
pub use merge_attempt::{
    MERGE_RETRY_AUTHORIZED, MergeAnswer, MergeAttempts, MergeBinding, MergeBlock, MergeClaim,
    MergeRetryClearance, MergeRetryQuestion,
};
pub use parent_delivery::{ParentDelivery, ParentResult};
pub use planner_actions::{ActionOutcome, PlannerAction, PlannerActionIntent};
pub use project_events::{ProjectAction, ProjectAudit, ProjectEvent};
pub use review_publication::{ReviewIntent, ReviewPublication, ReviewPublicationOutcome};
pub use settings::{
    Backups, BargePaths, EngineSettings, EngineStorage, LockedProfile, RetentionSettings,
    SettingsFile, SettingsSnapshot, SettingsValue, StorageError, StoragePlacement, VerifiedBackup,
};
pub use settings_decode::decode_settings;
pub use settings_domains::{
    DispatchMode, DispatchSettings, Hosts, NamedProfile, PauseDetail, PlannerClaim, PlannerModel,
    Profiles, ProjectSettings, Projects, RemovedProject, RemovedRepository, RepositorySettings,
    T3Settings, TestTempPlacement,
};
pub use task_rows::{RowSnooze, SnoozeOutcome, StoredDeliverySnooze};
pub use tells::{
    StoredTell, TellDelivery, TellDispatch, TellProject, TellRows, TellState, TellSubmission,
    WORKER_NOTICE_PREFIX,
};
pub use titles::{StoredTitle, TitleReceipt};
pub use usage::{ProfileUsage, SubscriptionPause, UsageWindow};
pub use volume::StorageDirectory;

const APPLICATION_ID: i32 = i32::from_be_bytes(*b"N070");
const SCHEMA_VERSION: i32 = 34;
/// The oldest schema this engine upgrades (Spec 070 ruling 59).
const OLDEST_UPGRADABLE_SCHEMA: i32 = 14;
const TASK_SCHEMA: &str = include_str!("tasks.sql");
const ARCHIVE_DUE: &str = "SELECT id FROM tasks WHERE id > ?1 AND archive_settled = 0
    AND phase IN ('done','cancelled') AND run IS NULL AND hold IS NULL
    UNION SELECT n.task_id FROM completion_notices n INDEXED BY pending_completion_notices
    CROSS JOIN tasks t ON t.id=n.task_id
    WHERE n.task_id > ?1 AND n.retry IS NOT NULL AND t.phase IN ('done','cancelled') AND t.run IS NULL
    AND NOT EXISTS (SELECT 1 FROM events e WHERE e.task_id = t.id AND e.kind = 'project_removed')
    ORDER BY 1 LIMIT ?2";
const ACTIVE_DUE: &str = "WITH cursor AS (SELECT coalesce((SELECT rowid FROM tasks WHERE id = ?2), 0) AS seq),
    due AS (
        SELECT rowid AS admitted, id FROM tasks INDEXED BY active_backstop_tasks
        WHERE (phase NOT IN ('done','cancelled') OR run IS NOT NULL) = 1
          AND (run IS NOT NULL OR phase NOT IN ('report_ready','blocked','error')
               OR phase = 'report_ready' AND coalesce(json_extract(report_task, '$.notice_attempted'), 0) = 0)
          AND (run IS NOT NULL OR coalesce(json_extract(question, '$.operator_decline'), '') != 'notified')
          AND NOT (phase IN ('done','cancelled') AND EXISTS
               (SELECT 1 FROM events e WHERE e.task_id = tasks.id AND e.kind = 'project_removed'))
          AND rowid > (SELECT seq FROM cursor)
        UNION SELECT t.rowid, n.task_id FROM task_prerequisite_notices n INDEXED BY pending_prerequisite_notices
        CROSS JOIN tasks t ON t.id = n.task_id
        WHERE t.rowid > (SELECT seq FROM cursor) AND n.attempted_at_ms IS NULL AND t.phase NOT IN ('done','cancelled')
        UNION SELECT t.rowid, w.task_id FROM task_prerequisite_waits w INDEXED BY pending_prerequisite_waits
        CROSS JOIN tasks t ON t.id = w.task_id
        WHERE t.rowid > (SELECT seq FROM cursor) AND w.released_at_ms IS NULL
          AND t.phase NOT IN ('done','cancelled')
          AND NOT EXISTS (
             SELECT 1 FROM task_dependencies d
             LEFT JOIN tasks p ON p.id = d.prerequisite_id
             WHERE d.task_id = w.task_id AND d.after_dispatch = 1
               AND coalesce(p.phase, '') != 'done'
          )
        ORDER BY admitted LIMIT ?1
    )
    SELECT due.id, CASE WHEN t.phase IN ('queued', 'working') AND t.entry = 'brief' AND t.run IS NULL
      AND json_extract(t.threads, '$.worker') IS NULL AND json_extract(t.threads, '$.reviewer') IS NULL
      AND t.id NOT IN (SELECT task_id FROM batch_configs)
      THEN 32 * coalesce(parent.rowid,t.rowid) + coalesce(e.shard_index,0) END,
      t.phase IN ('closing', 'done', 'cancelled'), t.queue_priority,
      CASE WHEN t.phase IN ('queued', 'working') AND t.run IS NULL
        AND json_type(t.brief, '$.text') = 'text'
      THEN json_extract(t.brief, '$.text') END
    FROM due CROSS JOIN tasks t ON t.id = due.id
    LEFT JOIN batch_executions e ON e.execution_id=t.id
    LEFT JOIN tasks parent ON parent.id=e.task_id ORDER BY due.admitted";
const SLOT_CANDIDATES: &str = "SELECT t.id, 32 * coalesce(parent.rowid,t.rowid) + coalesce(e.shard_index,0), 0, t.queue_priority,
    CASE WHEN json_type(t.brief, '$.text') = 'text' THEN json_extract(t.brief, '$.text') END
    FROM tasks t INDEXED BY slot_candidate_tasks
    LEFT JOIN batch_executions e ON e.execution_id=t.id
    LEFT JOIN tasks parent ON parent.id=e.task_id
    WHERE t.phase IN ('queued', 'working', 'reviewing') AND t.hold IS NULL AND t.question IS NULL
      AND (t.run IS NULL OR json_extract(t.run, '$.last_send_at_ms') IS NULL)
      AND t.id NOT IN (SELECT task_id FROM batch_configs)
    ORDER BY 2";
/// The audit kind that keeps a terminal task's unprepared-child launch record.
pub const UNPREPARED_CHILD_LAUNCH: &str = "unprepared_child_launch";
const DATABASE_FILE: &str = "engine.sqlite";
/// Task ids per `listed_rows` statement, below `SQLite`'s bound-variable limit.
const LISTED_ROWS_PER_QUERY: usize = 100;
const TASK_COLUMNS: &str = "id, reference, repository, base, entry, brief, phase, threads, run, pr, verdict, attempts, question, hold, origin_thread, report_task, work_continuation, queue_priority, merge_hold";
const LEGACY_PROJECT_IMPORT_JOURNAL: &str = "
CREATE TABLE IF NOT EXISTS legacy_project_import (
  singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
  pending TEXT CHECK (json_valid(pending))
) STRICT";
const BATCH_LIFECYCLE: &str = "(EXISTS (SELECT 1 FROM batch_configs WHERE task_id = tasks.id)
    OR EXISTS (SELECT 1 FROM batch_executions WHERE execution_id = tasks.id)) AS batch_lifecycle";
const PAPERCUT_TITLE: &str = "(SELECT CASE WHEN json_valid(i.snapshot) THEN
    CASE WHEN json_extract(i.snapshot, '$.kind')='papercut' AND json_type(i.snapshot, '$.title')='text'
    THEN json_extract(i.snapshot, '$.title') END END
    FROM planning_task_sources s JOIN planning_items i ON i.project=s.project AND i.id=s.item_id
    WHERE s.task_id=tasks.id) AS papercut_title";
const PUBLIC_NUMBER: &str =
    "(SELECT number FROM task_numbers WHERE task_id = tasks.id) AS public_number";
const OCCUPIED_SLOTS_INDEX: &str = "CREATE INDEX occupied_launch_slots ON tasks (id)
  WHERE json_extract(run, '$.last_send_at_ms') IS NOT NULL";
const ACP_SESSIONS: &str = "CREATE TABLE acp_sessions (
  task_id TEXT PRIMARY KEY REFERENCES tasks(id),
  reader BLOB NOT NULL CHECK (length(reader) = 32),
  writer BLOB CHECK (length(writer) = 32),
  controller BLOB NOT NULL CHECK (length(controller) = 32),
  controller_thread TEXT
) STRICT";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("could not prepare the engine data directory")]
    Storage(#[from] StorageError),
    #[error("unsupported engine database (application {application}, version {version})")]
    Incompatible { application: i32, version: i32 },
    #[error(
        "the engine database is schema {version}. This engine opens schema {OLDEST_UPGRADABLE_SCHEMA} or later"
    )]
    SchemaTooOld { version: i32 },
    #[error("could not verify the pre-upgrade engine database backup")]
    UpgradeBackup,
    #[error("stored task failed integrity validation")]
    UnreadableTask(Box<UnreadableTask>),
    #[error("task identity is immutable")]
    IdentityChanged,
    #[error("task changed since it was read")]
    StaleTask,
    #[error("review publication journal does not match the outstanding intent")]
    ReviewPublicationConflict,
    #[error("dependency change would create a cycle ({})", .path.join(" -> "))]
    DependencyCycle { path: Vec<String> },
    #[error("planning record was not found")]
    PlanningMissing,
    #[error("an active MCP token already has this name")]
    McpTokenNameConflict,
    #[error("could not generate an MCP token")]
    McpTokenEntropy,
    #[error("planning input is invalid")]
    PlanningInput,
    #[error("decision option labels must be distinct")]
    DuplicateDecisionOptionLabel,
    #[error("{0}")]
    RunwayRule(&'static str),
    #[error("The runway is waiting at \"{title}\". {action}")]
    RunwayGate { title: String, action: &'static str },
    #[error("milestone changed; current revision is {current}")]
    MilestoneConflict { current: i64 },
    #[error("milestone is {status}; current revision is {current}")]
    MilestoneStateConflict { status: String, current: i64 },
    #[error("stale_attempt: milestone attempt is no longer running; current revision is {current}")]
    MilestoneStaleAttempt { current: i64 },
    #[error("membership_conflict: lane {lane} is active in milestone {milestone}")]
    MilestoneMembershipConflict { lane: String, milestone: String },
    #[error("{0}")]
    MilestoneRule(&'static str),
    #[error("{0}")]
    MilestoneInput(&'static str),
    #[error("planning record conflicts with the current state")]
    PlanningConflict,
    #[error("Resolve the project's checkout cleanup obligations before removing it.")]
    ProjectCleanupPending,
    #[error("project {0:?} has already received 20 tells in the last hour. Send later.")]
    TellRateLimit(String),
    #[error("this worker run has already queued three notices")]
    WorkerNoticeRateLimit,
    #[error(
        "the offline project import is pending. Recover the Projects settings before starting this profile"
    )]
    ProjectImportPending,
    #[error("this restored repository needs task number recovery before admitting new tasks")]
    NumbersNeedSeed,
    #[error("the repository task number counter is exhausted")]
    NumberExhausted,
    #[error("the task allowance is no longer exhausted")]
    AllowanceNotExhausted,
    #[error("profile assignment requires a new frozen launch")]
    NoProfileLaunch,
    #[error("could not encode task state")]
    Encode(#[from] serde_json::Error),
    #[error("engine database operation failed")]
    Sqlite(#[from] rusqlite::Error),
}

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

struct AccountedUpdate<'a> {
    allowance: AllowanceObservation,
    board_state_changed: bool,
    effect: Option<AccountedEffect<'a>>,
    wave: Option<batch::WaveChange<'a>>,
}

enum AccountedEffect<'a> {
    Notice(&'a str, &'a TellSubmission<'a>, &'a str),
    CheckoutCleanup(CheckoutCleanup, CheckoutObject),
}

impl AccountedUpdate<'_> {
    fn apply(
        self,
        tx: &Transaction<'_>,
        task: &Task,
        event: &EventDraft,
    ) -> Result<Option<EventDraft>, StoreError> {
        allowance::observe(tx, task, self.allowance)?;
        let audit = match self.effect {
            Some(AccountedEffect::Notice(project, tell, id)) => {
                tells::insert_tell_in_tx(tx, project, tell, id)?;
                None
            }
            Some(AccountedEffect::CheckoutCleanup(finding, object)) => Some(
                checkout_cleanup::bind_close(tx, &task.identity().id, finding, object, event)?,
            ),
            None => None,
        };
        if self.board_state_changed {
            board_state::record(tx, &task.identity().id, event.at)?;
        }
        Ok(audit)
    }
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

/// Identity and revision remain available when the execution snapshot cannot be restored.
#[derive(Debug)]
pub struct UnreadableTask {
    pub identity: Identity,
    pub number: Option<i64>,
    pub version: i64,
    pub reference: String,
    pub cause: String,
}

#[derive(Default)]
pub struct TaskList {
    pub readable: Vec<TaskRow>,
    pub unreadable: Vec<UnreadableTask>,
}

/// Per-repository slot, in-flight and dispatch timing read for one scheduler pick.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RepositoryOccupancy {
    pub running: u32,
    pub active_in_flight: u32,
    pub last_dispatched_at_ms: u64,
}

/// Cluster slot usage and per-repository activity for one scheduler pick.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SlotOccupancy {
    pub slots: Slots,
    pub repositories: BTreeMap<String, RepositoryOccupancy>,
}

/// Seeded per-repository `(last_dispatched_at_ms, sequence)` and highest event sequence.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DispatchSeed {
    pub repositories: BTreeMap<String, (u64, u64)>,
    pub max_event_sequence: u64,
}

fn non_negative_ms(row: &Row<'_>, column: usize) -> rusqlite::Result<u64> {
    Ok(row
        .get::<_, Option<i64>>(column)?
        .and_then(|value| u64::try_from(value).ok())
        .unwrap_or(0))
}

fn declared_weight(row: &Row<'_>, column: usize) -> rusqlite::Result<Option<TaskWeight>> {
    // The SQL projection yields NULL for an absent or non-string brief text.
    let text = row.get_ref(column)?.as_str().ok();
    Ok(text.map(|brief| {
        BriefPolicy::parse(brief)
            .map(|policy| policy.weight())
            .unwrap_or_default()
    }))
}

fn read_seed(row: &Row<'_>) -> rusqlite::Result<TaskSeed> {
    let priority = match row.get::<_, String>(3)?.as_str() {
        "promoted" => QueuePriority::Promoted,
        _ => QueuePriority::Normal,
    };
    let weight = declared_weight(row, 4)?;
    Ok(TaskSeed {
        id: row.get(0)?,
        admission_order: row.get::<_, Option<i64>>(1)?.filter(|_| weight.is_some()),
        closeout: row.get(2)?,
        queue_priority: priority,
        weight: weight.unwrap_or_default(),
    })
}

/// Scheduling facts for one task from the active backstop scan.
#[derive(Debug, PartialEq, Eq)]
pub struct TaskSeed {
    /// The durable task ID.
    pub id: String,
    /// The capacity queue ordinal for tasks awaiting a slot with readable brief
    /// text. The paged scan reports it only before the first role.
    pub admission_order: Option<i64>,
    /// Whether the task is closing or settling terminal work.
    pub closeout: bool,
    /// Queue dispatch order for capacity waiters.
    pub queue_priority: QueuePriority,
    /// The slot weight used when the seed has an admission ordinal.
    pub weight: TaskWeight,
}

/// A task row with its public number. Equality fences the durable task state
/// and version, independent of number backfill and linked item title edits.
#[derive(Debug, Clone)]
pub struct TaskRow {
    pub task: Task,
    pub version: i64,
    pub number: Option<i64>,
}

impl PartialEq for TaskRow {
    fn eq(&self, other: &Self) -> bool {
        self.version == other.version && self.task == other.task
    }
}

impl Eq for TaskRow {}

/// Task-scoped credential digests. The database never holds raw ACP keys.
pub struct AcpSession {
    pub reader: [u8; 32],
    pub writer: Option<[u8; 32]>,
    pub controller: [u8; 32],
    /// The issuing T3 thread, when the session was bound by one.
    pub controller_thread: Option<String>,
}

/// Durable inputs resolved by service admission and committed with the task.
#[derive(Default)]
pub struct TaskAdmissionFacts<'a> {
    pub prerequisites: &'a [String],
    pub usage_permission: Option<planning::UsagePermission<'a>>,
    pub affected_tests: bool,
    pub batch: Option<&'a batch::Admission>,
    /// Project and lane selected by a direct task add.
    pub runway_lane: Option<(&'a str, &'a str)>,
}

/// Pending completion notice recipient (`None` for the dispatching planner, `Some(thread)` for a watcher).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionNotice {
    pub watcher: Option<String>,
    pub retry: bool,
}

pub type PruneOwners = BTreeMap<String, (String, Option<(i64, u32)>)>;

pub struct Store {
    connection: Connection,
    plan_steps:
        std::cell::RefCell<std::collections::HashMap<String, (i64, Vec<planning::PlanLane>)>>,
}

/// Accept a guarded write only when it changed exactly one row.
fn one_row(changed: usize) -> Result<(), StoreError> {
    (changed == 1).then_some(()).ok_or(StoreError::StaleTask)
}

fn read_task_row(db: &Connection, id: &str) -> Result<Option<TaskRow>, StoreError> {
    db
            .query_row(
                &format!(
                    "SELECT {TASK_COLUMNS}, version, {PUBLIC_NUMBER}, {PAPERCUT_TITLE}, {BATCH_LIFECYCLE} FROM tasks WHERE id = ?1"
                ),
                [id],
                decode_listed_row,
            )
            .optional()?
            .transpose()
            .map_err(StoreError::UnreadableTask)
}

impl Store {
    /// Begin an immediate write transaction, so a concurrent writer waits its turn.
    ///
    /// # Errors
    /// Returns an error if `SQLite` cannot begin the transaction.
    fn write_transaction(&mut self) -> Result<Transaction<'_>, StoreError> {
        Ok(self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?)
    }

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

    fn connect_database(path: &Path, flags: OpenFlags) -> Result<Connection, StoreError> {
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
            tx.execute_batch(planning::MILESTONE_ROW_SCHEMA)?;
            tx.execute_batch(planning::MILESTONE_SCHEMA)?;
        } else if version < 24 {
            planning::upgrade_milestone_schema_v24(tx)?;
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
            planning::upgrade_milestone_schema_v31(tx)?;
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

    fn verified_copy(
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

    /// Read a task with the exact version required for compare-and-set.
    /// # Errors
    /// Returns an error if the row cannot be read or decoded.
    pub fn row(&self, id: &str) -> Result<Option<TaskRow>, StoreError> {
        read_task_row(&self.connection, id)
    }

    /// Read active task IDs in admission order, with the ordinal for first workers.
    /// # Errors
    /// Returns an error if the database cannot read the page.
    pub fn active_ids(&self, after: Option<&str>, limit: u32) -> Result<Vec<TaskSeed>, StoreError> {
        let mut query = self.connection.prepare_cached(ACTIVE_DUE)?;
        let ids = query.query_map(params![limit, after.unwrap_or_default()], read_seed)?;
        Ok(ids.collect::<Result<_, _>>()?)
    }

    /// Every task whose next send needs a launch slot, whatever its role. A
    /// restart ranks those with readable brief text before assigning a slot.
    ///
    /// # Errors
    /// Returns an error if the database cannot read the tasks.
    pub fn slot_candidates(&self) -> Result<Vec<TaskSeed>, StoreError> {
        let mut query = self.connection.prepare_cached(SLOT_CANDIDATES)?;
        let seeds = query.query_map([], read_seed)?;
        Ok(seeds.collect::<Result<_, _>>()?)
    }

    /// Read the admission ordinal used to order capacity waiters across repositories.
    ///
    /// # Errors
    /// Returns an error if the task row cannot be read.
    pub fn admission_order(&self, id: &str) -> Result<i64, StoreError> {
        Ok(self
            .connection
            .prepare_cached(
                "SELECT 32 * coalesce(parent.rowid,t.rowid) + coalesce(e.shard_index,0)
              FROM tasks t LEFT JOIN batch_executions e ON e.execution_id=t.id
              LEFT JOIN tasks parent ON parent.id=e.task_id WHERE t.id=?1",
            )?
            .query_row([id], |row| row.get(0))?)
    }

    /// Read the IDs of tasks that hold a run.
    /// # Errors
    /// Returns an error if row custody cannot be read.
    pub fn run_ids(&self) -> Result<Vec<String>, StoreError> {
        let mut query = self
            .connection
            .prepare_cached("SELECT id FROM tasks WHERE run IS NOT NULL ORDER BY id")?;
        let rows = query.query_map([], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Count other tasks whose possibly sent run holds a launch slot, including
    /// how many are heavy. An occupied slot with unknown weight counts as heavy.
    /// # Errors
    /// Returns an error if row custody cannot be read.
    pub fn occupied_slots(&self, except: &str) -> Result<Slots, StoreError> {
        self.read_occupied_slots(except, |_| Ok(()))
    }

    /// Read total, heavy and per-repository occupancy, in-flight count and
    /// latest dispatch timestamp for one scheduler pick.
    ///
    /// # Errors
    /// Returns an error if row custody cannot be read.
    pub fn slot_occupancy(&self) -> Result<SlotOccupancy, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT repository,
                    phase,
                    CASE WHEN phase NOT IN ('done', 'cancelled')
                          AND json_extract(run, '$.last_send_at_ms') IS NOT NULL
                         THEN 1 ELSE 0 END,
                    CASE WHEN phase NOT IN ('done', 'cancelled')
                          AND json_extract(run, '$.last_send_at_ms') IS NOT NULL
                          AND json_type(brief, '$.text') = 'text'
                         THEN json_extract(brief, '$.text') END,
                    CASE WHEN json_type(run, '$.last_send_at_ms') = 'integer'
                         THEN json_extract(run, '$.last_send_at_ms') END,
                    CASE WHEN json_type(run, '$.launch.started_at') = 'integer'
                         THEN json_extract(run, '$.launch.started_at') END
             FROM tasks
             WHERE (phase NOT IN ('done', 'cancelled') OR run IS NOT NULL)
               AND NOT EXISTS (SELECT 1 FROM batch_configs WHERE task_id=tasks.id)",
        )?;
        let mut rows = query.query([])?;
        let mut occupancy = SlotOccupancy::default();
        while let Some(row) = rows.next()? {
            let origin = row.get::<_, String>(0)?.to_ascii_lowercase();
            let phase = row.get::<_, String>(1)?;
            let is_running = row.get::<_, i64>(2)? != 0;
            let is_active = matches!(phase.as_str(), "working" | "reviewing" | "merging");
            let dispatched = non_negative_ms(row, 4)?.max(non_negative_ms(row, 5)?);
            if is_running {
                occupancy
                    .slots
                    .add(declared_weight(row, 3)?.unwrap_or(TaskWeight::Heavy));
            }
            if is_running || is_active || dispatched > 0 {
                let entry = occupancy.repositories.entry(origin).or_default();
                if is_running {
                    entry.running = entry.running.saturating_add(1);
                }
                if is_active {
                    entry.active_in_flight = entry.active_in_flight.saturating_add(1);
                }
                entry.last_dispatched_at_ms = entry.last_dispatched_at_ms.max(dispatched);
            }
        }
        Ok(occupancy)
    }

    /// Seed per-repository `(last_dispatched_at_ms, sequence)` from the
    /// dispatch summary and active task runs, plus the highest event sequence.
    ///
    /// # Errors
    /// Returns an error if the seed cannot be read.
    pub fn latest_dispatches_by_repository(&self) -> Result<DispatchSeed, StoreError> {
        let mut repositories: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        let mut query = self
            .connection
            .prepare_cached("SELECT origin, at, sequence FROM dispatch_recency")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let origin = row.get(0)?;
            repositories.insert(origin, (non_negative_ms(row, 1)?, non_negative_ms(row, 2)?));
        }
        let max_event_sequence = self
            .connection
            .prepare_cached("SELECT coalesce(MAX(sequence), 0) FROM events")?
            .query_row([], |row| non_negative_ms(row, 0))?;
        for (origin, entry) in self.slot_occupancy()?.repositories {
            if entry.last_dispatched_at_ms > 0 {
                let candidate = (entry.last_dispatched_at_ms, 0);
                repositories
                    .entry(origin)
                    .and_modify(|current| {
                        if candidate > *current {
                            *current = candidate;
                        }
                    })
                    .or_insert(candidate);
            }
        }
        Ok(DispatchSeed {
            repositories,
            max_event_sequence,
        })
    }

    fn read_occupied_slots(
        &self,
        except: &str,
        mut visit: impl FnMut(&Row<'_>) -> rusqlite::Result<()>,
    ) -> Result<Slots, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT CASE WHEN json_type(brief, '$.text') = 'text' THEN json_extract(brief, '$.text') END,
                    repository FROM tasks
             WHERE id <> ?1 AND phase NOT IN ('done', 'cancelled')
             AND json_extract(run, '$.last_send_at_ms') IS NOT NULL",
        )?;
        let mut rows = query.query([except])?;
        let mut occupied = Slots::default();
        while let Some(row) = rows.next()? {
            occupied.add(declared_weight(row, 0)?.unwrap_or(TaskWeight::Heavy));
            visit(row)?;
        }
        Ok(occupied)
    }

    /// Read the origins used to rank waiters before decoding task state.
    ///
    /// # Errors
    /// Returns an error if the database cannot read the origins.
    pub fn slot_origins(&self, ids: &[&str]) -> Result<BTreeMap<String, String>, StoreError> {
        let ids = serde_json::to_string(ids)?;
        let mut query = self.connection.prepare_cached(
            "SELECT t.id, t.repository FROM json_each(?1) ids JOIN tasks t ON t.id = ids.value
             WHERE t.phase IN ('queued', 'working', 'reviewing')
               AND t.hold IS NULL AND t.question IS NULL
               AND (t.run IS NULL OR json_extract(t.run, '$.last_send_at_ms') IS NULL)",
        )?;
        let origins = query.query_map([ids], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(origins.collect::<Result<_, _>>()?)
    }

    /// Count other held slots among the repositories in one project.
    /// # Errors
    /// Returns an error if row custody cannot be read.
    pub fn occupied_project_slots(
        &self,
        except: &str,
        repositories: &[String],
    ) -> Result<u32, StoreError> {
        let repositories = serde_json::to_string(repositories)?;
        Ok(self.connection.query_row(
            "SELECT count(*) FROM tasks
             WHERE id <> ?1 AND phase NOT IN ('done', 'cancelled')
             AND json_extract(run, '$.last_send_at_ms') IS NOT NULL
             AND EXISTS (SELECT 1 FROM json_each(?2) AS route
                 WHERE tasks.repository = route.value COLLATE NOCASE)",
            params![except, repositories],
            |row| row.get(0),
        )?)
    }

    /// Find nonterminal tasks whose managed checkout can occupy the project's workspace budget.
    /// # Errors
    /// Returns an error if task custody cannot be read.
    pub fn project_workspace_candidates(
        &self,
        except: &str,
        repositories: &[String],
    ) -> Result<Vec<(String, String)>, StoreError> {
        let repositories = serde_json::to_string(repositories)?;
        let mut query = self.connection.prepare_cached(
            "SELECT id, repository FROM tasks
             WHERE id <> ?1 AND phase NOT IN ('done', 'cancelled')
             AND id NOT IN (SELECT task_id FROM batch_configs)
             AND EXISTS (SELECT 1 FROM json_each(?2) AS route
                 WHERE tasks.repository = route.value COLLATE NOCASE)",
        )?;
        let rows = query.query_map(params![except, repositories], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Claim a periodic service pass, including across restarts.
    ///
    /// # Errors
    /// Returns a database error if the claim cannot be recorded.
    pub fn start_housekeeping(
        &self,
        name: &str,
        now: i64,
        interval: i64,
    ) -> Result<bool, StoreError> {
        Ok(self.connection.execute(
            "INSERT INTO housekeeping_runs VALUES (?1, ?2, ?2+30000)
            ON CONFLICT(name) DO UPDATE SET started_ms=excluded.started_ms, next_batch_ms=excluded.next_batch_ms
            WHERE next_batch_ms<=?2 OR (next_batch_ms IS NULL AND started_ms<=?2-?3)",
            params![name, now, interval],
        )? == 1)
    }

    /// End a drained sweep; a partial sweep remains due on the next eligible scheduler scan.
    ///
    /// # Errors
    /// Returns a database error if the cadence cannot be saved.
    pub fn finish_housekeeping(&self, name: &str) -> Result<(), StoreError> {
        let tx = self.connection.unchecked_transaction()?;
        tx.execute(
            "UPDATE housekeeping_runs SET next_batch_ms=NULL WHERE name=?1",
            [name],
        )?;
        if name == "archived_threads" {
            tx.execute("DELETE FROM thread_prune_refusals", [])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Refusals recorded during the current archived-thread sweep.
    ///
    /// # Errors
    /// Returns a database error if the refusals cannot be read.
    pub fn prune_refusals(
        &self,
    ) -> Result<std::collections::HashMap<(String, i64), i64>, StoreError> {
        let mut query = self
            .connection
            .prepare("SELECT thread, archived_ms, attempts FROM thread_prune_refusals")?;
        let rows = query.query_map([], |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Record a refusal; permanent refusals consume the retry allowance at once.
    ///
    /// # Errors
    /// Returns a database error if the refusal cannot be recorded.
    pub fn record_prune_refusal(
        &self,
        thread: &str,
        stamp: i64,
        busy: bool,
    ) -> Result<(), StoreError> {
        self.connection.execute("INSERT INTO thread_prune_refusals VALUES (?1, ?2, ?3) ON CONFLICT(thread, archived_ms) DO UPDATE SET attempts=CASE WHEN ?3=1 THEN attempts+1 ELSE ?3 END", params![thread, stamp, if busy { 1 } else { 3 }])?;
        Ok(())
    }

    /// Native thread IDs owned exclusively by finished tasks and their prior prune attempts.
    ///
    /// # Errors
    /// Returns a database error if ownership cannot be read.
    pub fn prune_owners(&self) -> Result<PruneOwners, StoreError> {
        let mut query=self.connection.prepare_cached("WITH owned(task,thread,terminal) AS (
          SELECT id,thread,phase IN ('done','cancelled') AND run IS NULL FROM task_titles JOIN tasks ON tasks.id=task_titles.task_id
          UNION ALL SELECT id,json_extract(threads,'$.worker'),phase IN ('done','cancelled') AND run IS NULL FROM tasks
          UNION ALL SELECT id,json_extract(threads,'$.reviewer'),phase IN ('done','cancelled') AND run IS NULL FROM tasks
          UNION ALL SELECT tasks.id,workers.value,phase IN ('done','cancelled') AND run IS NULL FROM tasks, json_each(threads,'$.rotated_workers') workers
          UNION ALL SELECT id,origin_thread,0 FROM tasks
        ) SELECT o.thread,min(o.task),p.archived_ms,p.attempts FROM owned o
          LEFT JOIN thread_prune_attempts p ON p.thread=o.thread WHERE o.thread IS NOT NULL
          GROUP BY o.thread HAVING min(o.terminal)=1 AND count(DISTINCT o.task)=1")?;
        let rows = query.query_map([], |row| {
            Ok((
                row.get(0)?,
                (row.get(1)?, row.get::<_, Option<i64>>(2)?.zip(row.get(3)?)),
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Claim one deletion after a fresh inventory of the exact archive occurrence.
    ///
    /// # Errors
    /// Returns a database error if the attempt cannot be recorded.
    pub fn claim_thread_prune(&self, thread: &str, archived_ms: i64) -> Result<bool, StoreError> {
        Ok(self.connection.execute("INSERT INTO thread_prune_attempts VALUES (?1,?2,1)
           ON CONFLICT(thread) DO UPDATE SET archived_ms=?2, attempts=CASE WHEN archived_ms=?2 THEN attempts+1 ELSE 1 END
           WHERE archived_ms<>?2 OR attempts<4", params![thread,archived_ms])? == 1)
    }

    /// Release the prune intent once T3 confirms deletion of this occurrence.
    ///
    /// # Errors
    /// Returns a database error if the intent cannot be cleared.
    pub fn confirm_thread_prune(&self, thread: &str, archived_ms: i64) -> Result<(), StoreError> {
        self.connection.execute(
            "DELETE FROM thread_prune_attempts WHERE thread=?1 AND archived_ms=?2",
            params![thread, archived_ms],
        )?;
        Ok(())
    }

    /// Page terminal tasks with unfinished archival or undelivered notices.
    /// # Errors
    /// Returns an error if the pending archive page cannot be read.
    pub fn archive_due_ids(
        &self,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<String>, StoreError> {
        let mut query = self.connection.prepare_cached(ARCHIVE_DUE)?;
        let rows = query.query_map(params![after.unwrap_or_default(), limit], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Whether the exact terminal row still owes thread and checkout housekeeping.
    ///
    /// # Errors
    /// Returns an error if the receipt cannot be read.
    pub fn terminal_archive_pending(&self, row: &TaskRow) -> Result<bool, StoreError> {
        Ok(self.connection.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM tasks WHERE id = ?1 AND version = ?2
             AND archive_settled = 0 AND phase IN ('done','cancelled') AND run IS NULL AND hold IS NULL)",
        )?.query_row(params![row.task.identity().id, row.version], |row| row.get(0))?)
    }

    /// Find a settled task whose parent or retained role appears open in the shell.
    ///
    /// # Errors
    /// Returns an error if the stored binding cannot be read.
    pub fn settled_archive_binding(
        &self,
        id: &str,
        thread: &str,
        parent: bool,
    ) -> Result<Option<(String, i64)>, StoreError> {
        Ok(self.connection.prepare_cached(
            "SELECT repository, version FROM tasks WHERE id = ?1 AND archive_settled = 1
             AND phase IN ('done','cancelled') AND run IS NULL AND hold IS NULL
             AND (?3 OR ?2 IN (json_extract(threads, '$.worker'), json_extract(threads, '$.reviewer'))
                 OR ?2 IN (SELECT value FROM json_each(threads,'$.rotated_workers')))
             AND NOT EXISTS (SELECT 1 FROM events WHERE task_id = ?1 AND kind = 'project_removed')",
        )?.query_row(params![id, thread, parent], |row| Ok((row.get(0)?, row.get(1)?))).optional()?)
    }

    /// Record or reopen housekeeping for the observed task version.
    ///
    /// # Errors
    /// Returns an error if the receipt cannot be saved.
    pub fn set_archive_settled(
        &self,
        id: &str,
        version: i64,
        settled: bool,
    ) -> Result<bool, StoreError> {
        Ok(self.connection.prepare_cached(
            "UPDATE tasks SET archive_settled = ?3 WHERE id = ?1 AND version = ?2
             AND archive_settled != ?3 AND phase IN ('done','cancelled') AND run IS NULL AND hold IS NULL
             AND NOT EXISTS (SELECT 1 FROM events WHERE task_id = ?1 AND kind = 'project_removed')",
        )?.execute(params![id, version, settled])? == 1)
    }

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

    /// Whether any task retains this thread as its worker or reviewer.
    /// # Errors
    /// Returns an error if retained roles cannot be read.
    pub fn is_task_role_thread(&self, thread: &str) -> Result<bool, StoreError> {
        Ok(self
            .connection
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE ?1 IN
                   (json_extract(threads, '$.worker'), json_extract(threads, '$.reviewer'))
                   OR ?1 IN (SELECT value FROM json_each(threads,'$.rotated_workers')))",
            )?
            .query_row([thread], |row| row.get(0))?)
    }

    /// Read all tasks for the board, including terminal rows.
    /// # Errors
    /// Returns an error if the database cannot read or decode the rows.
    pub fn list(&self) -> Result<TaskList, StoreError> {
        self.list_rows("WHERE id NOT IN (SELECT execution_id FROM batch_executions) ORDER BY id")
    }

    /// Read restorable active rows that predate their native presentation binding.
    ///
    /// # Errors
    /// Returns an error if the database cannot read the task listing.
    pub fn tasks_without_titles(&self) -> Result<Vec<TaskRow>, StoreError> {
        Ok(self
            .list_rows(
                "WHERE phase NOT IN ('done','cancelled')
             AND NOT EXISTS (SELECT 1 FROM task_titles WHERE task_id = tasks.id)",
            )?
            .readable)
    }

    fn list_rows(&self, clause: &str) -> Result<TaskList, StoreError> {
        self.decode_listed(
            &format!(
                "SELECT {TASK_COLUMNS}, version, {PUBLIC_NUMBER}, {PAPERCUT_TITLE}, {BATCH_LIFECYCLE} FROM tasks {clause}"
            ),
            rusqlite::params_from_iter(std::iter::empty::<&str>()),
        )
    }

    /// Decode the stored snapshot of each named task, keeping damaged rows with
    /// the identity that still makes them addressable.
    ///
    /// # Errors
    /// Returns an error if the rows cannot be read or decoded.
    pub fn listed_rows(&self, ids: &[&str]) -> Result<TaskList, StoreError> {
        let mut tasks = TaskList::default();
        for chunk in ids.chunks(LISTED_ROWS_PER_QUERY) {
            let values = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let decoded = self.decode_listed(
                &format!(
                    "SELECT {TASK_COLUMNS}, version, {PUBLIC_NUMBER}, {PAPERCUT_TITLE}, {BATCH_LIFECYCLE}
                     FROM tasks WHERE id IN ({values}) ORDER BY id"
                ),
                rusqlite::params_from_iter(chunk.iter().copied()),
            )?;
            tasks.readable.extend(decoded.readable);
            tasks.unreadable.extend(decoded.unreadable);
        }
        Ok(tasks)
    }

    fn decode_listed(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> Result<TaskList, StoreError> {
        let mut query = self.connection.prepare_cached(sql)?;
        let mut tasks = TaskList::default();
        for row in query.query_map(params, decode_listed_row)? {
            match row? {
                Ok(row) => tasks.readable.push(row),
                Err(damaged) => tasks.unreadable.push(*damaged),
            }
        }
        Ok(tasks)
    }

    /// Admit a task with its prerequisites, lane link and any Low usage decision together.
    ///
    /// # Errors
    /// Returns an error if any part of admission cannot commit.
    pub fn create_with_facts(
        &mut self,
        task: &Task,
        event: &EventDraft,
        facts: TaskAdmissionFacts<'_>,
    ) -> Result<i64, StoreError> {
        let tx = self.write_transaction()?;
        match admit_in_runway(&tx, task, event, facts) {
            Ok(number) => {
                tx.commit()?;
                Ok(number)
            }
            Err(error @ StoreError::RunwayGate { .. }) => {
                // The gate check happens before any task write; commit only the mode change.
                tx.commit()?;
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    /// Amend a queued brief and replace its resolved dependency list together.
    ///
    /// # Errors
    /// Returns an error on a stale row, invalid dependency or transaction failure.
    pub fn save_brief_with_dependencies(
        &mut self,
        expected: &TaskRow,
        task: &Task,
        event: &EventDraft,
        prerequisites: &[String],
        clock: Option<DependencyClock<'_>>,
    ) -> Result<i64, StoreError> {
        self.save(
            expected,
            task,
            event,
            None,
            Some((prerequisites, clock)),
            None,
        )
    }

    /// Save the task and account for the lifecycle transition atomically.
    ///
    /// # Errors
    /// Returns an error on a stale task row, invalid allowance extension or database failure.
    pub fn save_accounted(
        &mut self,
        expected: &TaskRow,
        task: &Task,
        event: &EventDraft,
        group: Option<&str>,
        observation: AllowanceObservation,
        board_state_changed: bool,
    ) -> Result<i64, StoreError> {
        let update = AccountedUpdate {
            allowance: observation,
            board_state_changed,
            effect: None,
            wave: None,
        };
        self.save(expected, task, event, group, None, Some(update))
    }

    /// Save an execution row and its leased or settled wave in one transaction.
    ///
    /// # Errors
    /// Returns an error on a stale reservation, invalid lease or database failure.
    pub fn save_batch_wave(
        &mut self,
        expected: &TaskRow,
        task: &Task,
        event: &EventDraft,
        group: Option<&str>,
        observation: AllowanceObservation,
        wave: batch::WaveChange<'_>,
    ) -> Result<i64, StoreError> {
        let update = AccountedUpdate {
            allowance: observation,
            board_state_changed: false,
            effect: None,
            wave: Some(wave),
        };
        self.save(expected, task, event, group, None, Some(update))
    }

    /// Save an accounted task change and queue its direct notice atomically.
    ///
    /// # Errors
    /// Returns an error if the task is stale or the transaction fails.
    pub fn save_accounted_with_notice(
        &mut self,
        expected: &TaskRow,
        task: &Task,
        event: &EventDraft,
        observation: AllowanceObservation,
        board_state_changed: bool,
        notice: (&str, &TellSubmission<'_>, &str),
    ) -> Result<i64, StoreError> {
        let update = AccountedUpdate {
            allowance: observation,
            board_state_changed,
            effect: Some(AccountedEffect::Notice(notice.0, notice.1, notice.2)),
            wave: None,
        };
        self.save(expected, task, event, None, None, Some(update))
    }

    /// Save closeout and open its exact-directory cleanup obligation in the same transaction.
    ///
    /// # Errors
    /// Returns an error if the task is stale or either write fails.
    pub fn save_accounted_with_checkout_cleanup(
        &mut self,
        expected: &TaskRow,
        task: &Task,
        event: &EventDraft,
        observation: AllowanceObservation,
        board_state_changed: bool,
        cleanup: (CheckoutCleanup, CheckoutObject),
    ) -> Result<i64, StoreError> {
        if expected.task.phase() != Phase::Closing
            || task.phase() != Phase::Done
            || event.kind != "closed_checkout_retained"
        {
            return Err(StoreError::StaleTask);
        }
        let update = AccountedUpdate {
            allowance: observation,
            board_state_changed,
            effect: Some(AccountedEffect::CheckoutCleanup(cleanup.0, cleanup.1)),
            wave: None,
        };
        self.save(expected, task, event, None, None, Some(update))
    }

    /// Read Spec 053 counts for one candidate from the local engine database.
    /// `None` means the history could not be read and selection should use its
    /// weights alone. An empty history returns zero counts.
    #[must_use]
    pub fn rotation_counts(
        &self,
        role: Role,
        profile: &str,
        group: &str,
    ) -> Option<RotationCounts> {
        usage::counts(&self.connection, role, profile, group).ok()
    }

    /// Read the board's assignment windows and totals from recorded charges.
    ///
    /// # Errors
    /// Returns a database error if the recorded counts could not be read.
    pub fn profile_usage(&self) -> Result<ProfileUsage, StoreError> {
        Ok(usage::profile_usage(&self.connection)?)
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

    /// Read all subscription groups with a deadline in the future.
    ///
    /// # Errors
    /// Returns a database error if the active deadlines could not be read.
    pub fn active_provider_pauses(&self, now_ms: u64) -> Result<BTreeMap<String, u64>, StoreError> {
        Ok(usage::active_pauses(&self.connection, now_ms)?)
    }

    /// Read a single subscription group's deadline if it is still active.
    ///
    /// # Errors
    /// Returns a database error if the deadline could not be read.
    pub fn provider_pause(&self, group: &str, now_ms: u64) -> Result<Option<u64>, StoreError> {
        Ok(usage::active_pause(&self.connection, group, now_ms)?)
    }

    /// Whether this closeout owes the dispatching planner a completion notice
    /// (rulings 55 and 42). A report-only task that already sent its report
    /// notice is not owed a second one.
    fn completion_notice_owed(task: &Task) -> bool {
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

    #[expect(
        clippy::too_many_lines,
        reason = "keep lifecycle, wave and audit writes in one transaction"
    )]
    fn save(
        &mut self,
        expected: &TaskRow,
        task: &Task,
        event: &EventDraft,
        group: Option<&str>,
        prerequisites: Option<(&[String], Option<DependencyClock<'_>>)>,
        mut accounted: Option<AccountedUpdate<'_>>,
    ) -> Result<i64, StoreError> {
        if expected.task.identity() != task.identity() {
            return Err(StoreError::IdentityChanged);
        }
        let mut tx = self.write_transaction()?;
        let row = load(&tx, &task.identity().id)?.ok_or(StoreError::StaleTask)?;
        if row != *expected {
            return Err(StoreError::StaleTask);
        }
        persist(&tx, task, true)?;
        let shard = batch::execution(&tx, &task.identity().id)?;
        if let Some(shard) = &shard {
            let wave = accounted.as_mut().and_then(|update| update.wave.take());
            batch::save_execution(&tx, shard, &row.task, task, event, wave)?;
        } else if expected.task != *task {
            batch::propagate_controls(&tx, task, event)?;
        }
        if task.phase().is_terminal() {
            task_rows::forget(&tx, &task.identity().id)?;
            if !row.task.phase().is_terminal() {
                Self::enqueue_completion_notices(
                    &tx,
                    task,
                    shard.is_none() && Self::completion_notice_owed(task),
                )?;
            }
        }
        if let Some((prerequisites, clock)) = prerequisites {
            let id = &task.identity().id;
            dependencies::initial_edges(&tx, id, prerequisites)?;
            if let Some(clock) = clock {
                dependencies::record_board_gate(&tx, id, clock, event.at)?;
            }
        }
        let elapsed = accounted.as_ref().map(|update| update.allowance.elapsed_ms);
        let close_audit = accounted
            .map(|update| update.apply(&tx, task, event))
            .transpose()?
            .flatten();
        if let Some(elapsed_ms) = elapsed
            && let Some(shard) = &shard
            && let Some(parent) = load(&tx, &shard.task)?
        {
            let parent = parent.task;
            let charging = !parent.phase().is_terminal()
                && parent.hold().is_none()
                && parent.question().is_none()
                && batch::charging(&tx, &shard.task)?;
            allowance::observe(
                &tx,
                &parent,
                AllowanceObservation {
                    elapsed_ms,
                    charging,
                    extension: None,
                },
            )?;
        }
        let event = close_audit.as_ref().unwrap_or(event);
        if task.phase() == Phase::Done {
            tx.execute(
                "UPDATE acp_sessions SET writer = NULL WHERE task_id = ?1",
                [&task.identity().id],
            )?;
            if row.task.phase() != Phase::Done {
                append(
                    &tx,
                    &task.identity().id,
                    &EventDraft {
                        at: event.at,
                        kind: "entered_done".into(),
                        detail: String::new(),
                    },
                )?;
            }
        }
        append(&tx, &task.identity().id, event)?;
        if row.task.phase() != task.phase() {
            append(
                &tx,
                &task.identity().id,
                &EventDraft {
                    at: event.at,
                    kind: "phase_transition".into(),
                    detail: serde_json::json!({
                        "from": row.task.phase(),
                        "to": task.phase(),
                    })
                    .to_string(),
                },
            )?;
        }
        if let Some(group) = group {
            let launch = task
                .run()
                .filter(|run| !run.revoked() && run.last_send_at_ms().is_none())
                .filter(|_| row.task.run().is_none())
                .map(nucleus_core::Run::launch)
                .ok_or(StoreError::NoProfileLaunch)?;
            let profile = launch.profile().ok_or(StoreError::NoProfileLaunch)?;
            if let Ok(history) = tx.savepoint()
                && usage::record(&history, launch, &profile.id, group, event.at).is_ok()
            {
                let _ = history.commit();
            }
        }
        tx.commit()?;
        Ok(row.version + 1)
    }

    /// Rotate the reader and revoke any previous writer for an existing task.
    ///
    /// # Errors
    /// Returns an error if the task is missing or the session cannot be saved.
    pub fn bind_acp_reader(
        &self,
        id: &str,
        reader: [u8; 32],
        controller: [u8; 32],
        controller_thread: Option<&str>,
    ) -> Result<(), StoreError> {
        self.connection.execute(
            "INSERT INTO acp_sessions (task_id, reader, writer, controller, controller_thread)
             VALUES (?1, ?2, NULL, ?3, ?4) ON CONFLICT(task_id) DO UPDATE
               SET reader = excluded.reader, writer = NULL,
                   controller = excluded.controller, controller_thread = excluded.controller_thread",
            params![id, reader, controller, controller_thread],
        )?;
        Ok(())
    }

    /// Read the session's verifiers for this exact task.
    ///
    /// # Errors
    /// Returns an error if the credential record is unreadable.
    pub fn acp_session(&self, id: &str) -> Result<Option<AcpSession>, StoreError> {
        Ok(self
            .connection
            .query_row(
                "SELECT reader, writer, controller, controller_thread FROM acp_sessions WHERE task_id = ?1",
                [id],
                |row| {
                    Ok(AcpSession {
                        reader: row.get(0)?,
                        writer: row.get(1)?,
                        controller: row.get(2)?,
                        controller_thread: row.get(3)?,
                    })
                },
            )
            .optional()?)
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

    fn last_event_text(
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

fn load(connection: &Connection, id: &str) -> rusqlite::Result<Option<TaskRow>> {
    connection
        .query_row(
            &format!("SELECT {TASK_COLUMNS}, version, {PUBLIC_NUMBER}, {PAPERCUT_TITLE}, {BATCH_LIFECYCLE} FROM tasks WHERE id = ?1"),
            [id],
            decode_row,
        )
        .optional()
}

fn decode_row(row: &Row<'_>) -> rusqlite::Result<TaskRow> {
    Ok(TaskRow {
        task: decode_display_task(row)?,
        version: row.get("version")?,
        number: row.get("public_number")?,
    })
}

fn decode_listed_row(row: &Row<'_>) -> rusqlite::Result<Result<TaskRow, Box<UnreadableTask>>> {
    match decode_row(row) {
        Ok(task) => Ok(Ok(task)),
        Err(rusqlite::Error::FromSqlConversionFailure(_, _, cause)) => {
            let identity: Identity = serde_json::from_value(identity_columns(row)?)
                .map_err(|error| decode_error(0, error))?;
            let number: Option<i64> = row.get("public_number")?;
            let reference = number.map_or_else(
                || identity.reference.clone(),
                |n| numbers::reference(&identity.repository, n),
            );
            Ok(Err(Box::new(UnreadableTask {
                identity,
                number,
                reference,
                version: row.get("version")?,
                cause: cause.to_string(),
            })))
        }
        Err(error) => Err(error),
    }
}

fn identity_columns(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": row.get::<_, String>(0)?,
        "reference": row.get::<_, String>(1)?,
        "repository": row.get::<_, String>(2)?,
        "base": row.get::<_, String>(3)?,
        "entry": row.get::<_, String>(4)?,
        "origin_thread": row.get::<_, Option<String>>(14)?,
    }))
}

fn decode_display_task(row: &Row<'_>) -> rusqlite::Result<Task> {
    let mut task = decode_task(row)?;
    task.papercut_title = row.get("papercut_title")?;
    Ok(task)
}

fn decode_task(row: &Row<'_>) -> rusqlite::Result<Task> {
    let value = json!({
        "identity": identity_columns(row)?,
        "brief": json_column(row, 5)?,
        "phase": row.get::<_, String>(6)?,
        "threads": json_column(row, 7)?,
        "run": json_column(row, 8)?,
        "pr": json_column(row, 9)?,
        "verdict": json_column(row, 10)?,
        "attempts": row.get::<_, u8>(11)?,
        "question": json_column(row, 12)?,
        "hold": json_column(row, 13)?,
        "report_task": json_column(row, 15)?,
        "work_continuation": json_column(row, 16)?,
        "queue_priority": row.get::<_, String>(17)?,
        "merge_hold": json_column(row, 18)?,
        "batch_lifecycle": row.get::<_, bool>("batch_lifecycle")?,
    });
    serde_json::from_value(value).map_err(|error| decode_error(0, error))
}

fn json_column(row: &Row<'_>, column: usize) -> rusqlite::Result<Value> {
    match row.get::<_, Option<String>>(column)? {
        Some(text) => serde_json::from_str(&text).map_err(|error| decode_error(column, error)),
        None => Ok(Value::Null),
    }
}

fn decode_error(column: usize, error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, Box::new(error))
}

/// Admit a task and link it to its runway phase when it names a lane.
///
/// A gate that holds the runway is checked before anything is written. The
/// caller commits on that error so a Ready runway's mode change still persists.
fn admit_in_runway(
    tx: &Transaction<'_>,
    task: &Task,
    event: &EventDraft,
    facts: TaskAdmissionFacts<'_>,
) -> Result<i64, StoreError> {
    let runway_lane = facts.runway_lane;
    let phase = match runway_lane {
        Some((project, lane)) => planning::admission_phase(tx, project, lane)?,
        None => None,
    };
    let number = admit(tx, task, event, facts)?;
    if let Some((project, lane)) = runway_lane {
        planning::insert_task_link(tx, &task.identity().id, project, lane, phase.as_deref())?;
        if let Some(actor) = task.identity().origin_thread.as_deref() {
            planning::runway_loop::lane_acted(tx, project, lane, actor, event.at)?;
        }
    }
    Ok(number)
}

fn admit(
    tx: &Transaction<'_>,
    task: &Task,
    event: &EventDraft,
    facts: TaskAdmissionFacts<'_>,
) -> Result<i64, StoreError> {
    let identity = task.identity();
    let number = numbers::reserve(tx, identity)?;
    persist(tx, task, false)?;
    numbers::assign(tx, &identity.id, &identity.repository, number)?;
    append(tx, &identity.id, event)?;
    board_state::record(tx, &identity.id, event.at)?;
    allowance::admit(tx, &identity.id, facts.affected_tests)?;
    if let Some(batch) = facts.batch {
        batch::insert(tx, &identity.id, batch, event.at)?;
        batch::start_executions(tx, task, event.at)?;
    }
    if !facts.prerequisites.is_empty() {
        dependencies::initial_edges(tx, &identity.id, facts.prerequisites)?;
    }
    if let Some(permission) = facts.usage_permission {
        let reference = numbers::reference(&identity.repository, number);
        planning::decisions::insert_usage_permission(tx, &identity.id, &reference, &permission)?;
    }
    Ok(number)
}

fn persist(tx: &Transaction<'_>, task: &Task, update: bool) -> Result<(), StoreError> {
    let identity = task.identity();
    let snapshot = serde_json::to_value(task)?;
    let mut sql = format!(
        "INSERT INTO tasks ({TASK_COLUMNS}) VALUES (\n        :id, :reference, :repository, :base, :entry, :brief, :phase, :threads,\n        :run, :pr, :verdict, :attempts, :question, :hold, :origin_thread, :report_task, :work_continuation, :queue_priority, :merge_hold)"
    );
    if update {
        sql.push_str(" ON CONFLICT(id) DO UPDATE SET\n            brief = excluded.brief, phase = excluded.phase, threads = excluded.threads,\n            run = excluded.run, pr = excluded.pr, verdict = excluded.verdict,\n            attempts = excluded.attempts, question = excluded.question, hold = excluded.hold,\n            report_task = excluded.report_task, work_continuation = excluded.work_continuation,\n            queue_priority = excluded.queue_priority, merge_hold = excluded.merge_hold, version = tasks.version + 1");
    }
    let nullable_json = |key: &str| (!snapshot[key].is_null()).then(|| snapshot[key].to_string());
    tx.execute(
        &sql,
        named_params! {
            ":id": identity.id,
            ":reference": identity.reference,
            ":repository": identity.repository,
            ":base": identity.base,
            ":entry": snapshot["identity"]["entry"].as_str(),
            ":brief": snapshot["brief"].to_string(),
            ":phase": snapshot["phase"].as_str(),
            ":threads": snapshot["threads"].to_string(),
            ":run": nullable_json("run"),
            ":pr": nullable_json("pr"),
            ":verdict": nullable_json("verdict"),
            ":attempts": task.attempts(),
            ":question": nullable_json("question"),
            ":hold": nullable_json("hold"),
            ":origin_thread": identity.origin_thread,
            ":report_task": nullable_json("report_task"),
            ":work_continuation": nullable_json("work_continuation"),
            ":queue_priority": if task.queue_priority().is_promoted() { "promoted" } else { "normal" },
            ":merge_hold": nullable_json("merge_hold"),
        },
    )?;
    Ok(())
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

fn append(tx: &Transaction<'_>, id: &str, event: &EventDraft) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO events (task_id, at, kind, detail) VALUES (?1, ?2, ?3, ?4)",
        params![id, event.at, event.kind, event.detail],
    )?;
    Ok(())
}

pub(crate) fn bounded_key(value: &str, max_len: usize) -> bool {
    !matches!(value, "" | "." | "..")
        && value.len() <= max_len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod completion_notice_tests {
    use nucleus_core::{Entry, Head, Identity, Task};
    use serde_json::{Value, json};

    use crate::{
        AllowanceObservation, EventDraft, Store, TaskAdmissionFacts, TaskRow, settings::test_store,
    };

    const PLAIN: &str = "---\nqueue:\n  complexity: low\n---\n# Fix rounding";
    const ON: &str = "---\nqueue:\n  notifyOriginOnCloseout: true\n---\n# Fix rounding";
    const OFF: &str = "---\nqueue:\n  notifyOriginOnCloseout: false\n---\n# Fix rounding";

    fn identity(id: &str) -> Identity {
        Identity {
            id: id.into(),
            reference: id.into(),
            repository: "fixture/repo".into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        }
    }

    fn event(kind: &str) -> EventDraft {
        EventDraft {
            at: 1,
            kind: kind.into(),
            detail: String::new(),
        }
    }

    fn fixture() -> (tempfile::TempDir, Store) {
        nucleus_core::enable_test_fsync_elision!();
        let temporary = tempfile::tempdir().expect("fixture home");
        let root = temporary.path().canonicalize().expect("canonical home");
        let store = test_store(&root.join("engine"));
        (temporary, store)
    }

    fn save(store: &mut Store, row: &TaskRow, task: &Task, event: &EventDraft) {
        let idle = AllowanceObservation {
            elapsed_ms: 0,
            charging: false,
            extension: None,
        };
        store
            .save_accounted(row, task, event, None, idle, false)
            .unwrap();
    }

    /// Move the stored task to `phase` through the same save path closeout uses.
    fn settle(store: &mut Store, id: &str, phase: &str) {
        let row = store.row(id).unwrap().unwrap();
        let mut value = serde_json::to_value(&row.task).unwrap();
        value["phase"] = json!(phase);
        let settled: Task = serde_json::from_value(value).unwrap();
        save(store, &row, &settled, &event("settled"));
    }

    fn vm_steps<T>(store: &Store, sql: &str, read: impl FnOnce() -> T) -> (T, i32) {
        use rusqlite::StatementStatus::VmStep;

        store
            .connection
            .prepare_cached(sql)
            .unwrap()
            .reset_status(VmStep);
        let result = read();
        let steps = store
            .connection
            .prepare_cached(sql)
            .unwrap()
            .get_status(VmStep);
        (result, steps)
    }

    #[test]
    fn archive_page_work_is_constant_across_settled_history() {
        let (_home, mut store) = fixture();
        let finish = |store: &mut Store, id: &str, brief: &str| {
            store
                .create_with_facts(
                    &Task::new(identity(id), brief.into(), None),
                    &event("admitted"),
                    TaskAdmissionFacts::default(),
                )
                .unwrap();
            settle(store, id, "cancelled");
            store.row(id).unwrap().unwrap()
        };
        finish(&mut store, "outstanding", OFF);
        let reopened = finish(&mut store, "reopened", OFF);
        let notice = finish(&mut store, "notice-only", ON);
        for row in [&reopened, &notice] {
            assert!(
                store
                    .set_archive_settled(&row.task.identity().id, row.version, true)
                    .unwrap()
            );
        }
        save(
            &mut store,
            &reopened,
            &reopened.task,
            &event("binding_changed"),
        );
        assert!(
            !store
                .set_archive_settled("reopened", reopened.version, true)
                .unwrap()
        );
        assert_eq!(
            store.archive_due_ids(None, 32).unwrap(),
            ["notice-only", "outstanding", "reopened"]
        );

        let steps = |store: &Store| {
            let (ids, steps) = vm_steps(store, super::ARCHIVE_DUE, || {
                store.archive_due_ids(Some("notice-only"), 32).unwrap()
            });
            assert_eq!(ids, ["outstanding", "reopened"]);
            steps
        };
        let before = steps(&store);
        for number in 0..256 {
            let id = format!("past-{number:03}");
            let row = finish(&mut store, &id, ON);
            assert!(store.set_archive_settled(&id, row.version, true).unwrap());
            store
                .set_completion_notice(&id, None, Some(false), None, &event("notice_sent"))
                .unwrap();
        }
        assert_eq!(
            steps(&store),
            before,
            "settled history must not add SQLite VM steps"
        );
        assert_eq!(
            store.archive_due_ids(None, 32).unwrap(),
            ["notice-only", "outstanding", "reopened"]
        );
    }

    #[test]
    fn active_page_and_slot_candidate_work_are_constant_across_settled_history() {
        let (_home, mut store) = fixture();
        for id in ["z-first", "a-last"] {
            store
                .create_with_facts(
                    &Task::new(identity(id), PLAIN.into(), None),
                    &event("admitted"),
                    TaskAdmissionFacts::default(),
                )
                .unwrap();
        }
        let active_steps = |after, expected: &[&str]| {
            let (seeds, steps) = vm_steps(&store, super::ACTIVE_DUE, || {
                store.active_ids(after, 32).unwrap()
            });
            assert_eq!(
                seeds.into_iter().map(|seed| seed.id).collect::<Vec<_>>(),
                expected
            );
            steps
        };
        let slot_steps = || {
            let (seeds, steps) = vm_steps(&store, super::SLOT_CANDIDATES, || {
                store.slot_candidates().unwrap()
            });
            assert_eq!(
                seeds.into_iter().map(|seed| seed.id).collect::<Vec<_>>(),
                ["z-first", "a-last"]
            );
            steps
        };
        let first_page = active_steps(None, &["z-first", "a-last"]);
        let next_page = active_steps(Some("z-first"), &["a-last"]);
        let slots = slot_steps();

        store.connection.execute_batch(
            "WITH RECURSIVE past(n) AS (VALUES(1) UNION ALL SELECT n + 1 FROM past WHERE n < 10000)
             INSERT INTO tasks (id, reference, repository, base, entry, brief, phase, threads,
                                report_task, question, archive_settled)
             SELECT 'past-' || n, 'past-' || n, repository, base, entry, brief,
                    CASE n % 6 WHEN 0 THEN 'done' WHEN 1 THEN 'cancelled' WHEN 2 THEN 'blocked'
                        WHEN 3 THEN 'error' WHEN 4 THEN 'report_ready' ELSE 'reviewing' END,
                    threads, CASE WHEN n % 6 = 4 THEN '{\"notice_attempted\":true}' END,
                    CASE WHEN n % 6 = 5 THEN '{\"operator_decline\":\"notified\"}' END,
                    n % 6 IN (0, 1)
             FROM past CROSS JOIN tasks WHERE id = 'z-first';
             INSERT INTO task_prerequisite_notices (task_id, release_version, detail, attempted_at_ms)
             SELECT id, 1, '{}', 10 FROM tasks WHERE id LIKE 'past-%';
             INSERT INTO task_prerequisite_waits (task_id, reason, released_at_ms)
             SELECT id, 'released fixture wait', 10 FROM tasks WHERE id LIKE 'past-%';",
        ).unwrap();

        assert_eq!(
            active_steps(None, &["z-first", "a-last"]),
            first_page,
            "first page VM steps"
        );
        assert_eq!(
            active_steps(Some("z-first"), &["a-last"]),
            next_page,
            "cursor page VM steps"
        );
        assert_eq!(slot_steps(), slots, "slot candidate VM steps");
    }

    #[test]
    fn upgrading_schema_32_preserves_active_page_order_and_prerequisites() {
        let (home, mut store) = fixture();
        for task in [
            Task::new(identity("z-active"), PLAIN.into(), None),
            Task::new_report_only(identity("m-wait"), PLAIN.into(), "fixture".into(), None),
            Task::new_report_only(identity("a-notice"), PLAIN.into(), "fixture".into(), None),
            Task::new(identity("prerequisite"), PLAIN.into(), None),
        ] {
            store
                .create_with_facts(&task, &event("admitted"), TaskAdmissionFacts::default())
                .unwrap();
        }
        settle(&mut store, "m-wait", "blocked");
        settle(&mut store, "a-notice", "error");
        settle(&mut store, "prerequisite", "done");
        store
            .connection
            .execute_batch(
                "DROP INDEX active_backstop_tasks;
             DROP INDEX slot_candidate_tasks;
             DROP INDEX pending_prerequisite_waits;
             DROP TRIGGER dispatch_recency_event;
             DROP TABLE dispatch_recency;
             INSERT INTO task_dependencies VALUES ('m-wait', 'prerequisite', 1);
             INSERT INTO task_prerequisite_waits VALUES ('m-wait', 'fixture wait', NULL);
             INSERT INTO task_prerequisite_notices (task_id, release_version, detail)
             VALUES ('a-notice', 2, '{}'), ('z-active', 1, '{}');
             PRAGMA user_version = 32;",
            )
            .unwrap();
        drop(store);

        let reopened = test_store(&home.path().canonicalize().unwrap().join("engine"));
        assert_eq!(
            reopened
                .connection
                .pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
                .unwrap(),
            super::SCHEMA_VERSION
        );
        let ids = |after, limit| {
            reopened
                .active_ids(after, limit)
                .unwrap()
                .into_iter()
                .map(|seed| seed.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(None, 2), ["z-active", "m-wait"]);
        assert_eq!(ids(Some("m-wait"), 2), ["a-notice"]);
        assert!(ids(Some("a-notice"), 2).is_empty());
        assert_eq!(reopened.slot_candidates().unwrap()[0].id, "z-active");
    }

    #[test]
    fn a_closeout_owes_a_notice_unless_its_brief_opts_out() {
        let (_home, mut store) = fixture();
        for (id, brief) in [
            ("plain-done", PLAIN),
            ("plain-cancelled", PLAIN),
            ("off-done", OFF),
            ("on-done", ON),
        ] {
            store
                .create_with_facts(
                    &Task::new(identity(id), brief.into(), None),
                    &event("admitted"),
                    TaskAdmissionFacts::default(),
                )
                .unwrap();
        }
        settle(&mut store, "plain-done", "done");
        settle(&mut store, "plain-cancelled", "cancelled");
        settle(&mut store, "off-done", "done");
        settle(&mut store, "on-done", "done");

        assert_eq!(store.completion_notice("plain-done").unwrap(), Some(false));
        assert_eq!(
            store.completion_notice("plain-cancelled").unwrap(),
            Some(false)
        );
        assert_eq!(store.completion_notice("off-done").unwrap(), None);
        assert_eq!(store.completion_notice("on-done").unwrap(), Some(false));
    }

    #[test]
    fn a_report_only_task_sends_no_second_notice_after_its_report_notice() {
        let (_home, mut store) = fixture();
        let head: Head = serde_json::from_value(json!("a".repeat(40))).unwrap();
        for id in ["unreported", "reported"] {
            store
                .create_with_facts(
                    &Task::new_report_only(
                        identity(id),
                        PLAIN.into(),
                        "fixture".into(),
                        Some(("qa".into(), head.clone())),
                    ),
                    &event("admitted"),
                    TaskAdmissionFacts::default(),
                )
                .unwrap();
        }

        // The worker reported, and the report notice went to the planner.
        let row = store.row("reported").unwrap().unwrap();
        let mut value: Value = serde_json::to_value(&row.task).unwrap();
        value["phase"] = json!("report_ready");
        value["report_task"]["delivery"] = json!({
            "artifact": {"key": "qa/fix", "version": 1, "digest": "fixture"},
            "summary": "Synthetic report"
        });
        let mut reported: Task = serde_json::from_value(value).unwrap();
        reported.mark_report_notice_attempted();
        save(&mut store, &row, &reported, &event("reported"));

        settle(&mut store, "unreported", "cancelled");
        settle(&mut store, "reported", "cancelled");

        assert_eq!(store.completion_notice("unreported").unwrap(), Some(false));
        assert_eq!(store.completion_notice("reported").unwrap(), None);
    }

    #[test]
    fn watchers_expand_completion_notices_once_per_recipient() {
        let (_home, mut store) = fixture();
        let mut origin_identity = identity("watched");
        origin_identity.origin_thread = Some("origin-planner".into());
        store
            .create_with_facts(
                &Task::new(origin_identity, PLAIN.into(), None),
                &event("admitted"),
                TaskAdmissionFacts::default(),
            )
            .unwrap();
        store
            .create_with_facts(
                &Task::new(identity("opt-out"), OFF.into(), None),
                &event("admitted"),
                TaskAdmissionFacts::default(),
            )
            .unwrap();

        for (task, thread, at) in [
            ("watched", "origin-planner", 10),
            ("watched", "other-planner", 11),
            ("watched", "unwatched-planner", 12),
            ("watched", "other-planner", 13),
            ("opt-out", "other-planner", 14),
        ] {
            assert!(store.watch_task(task, thread, at).unwrap().unwrap().1);
        }
        assert!(
            store
                .unwatch_task("watched", "unwatched-planner")
                .unwrap()
                .is_some()
        );
        assert_eq!(
            store
                .watcher_summary("watched", Some("other-planner"))
                .unwrap(),
            (2, true)
        );
        assert_eq!(
            store
                .watcher_summary("watched", Some("unwatched-planner"))
                .unwrap(),
            (2, false)
        );

        settle(&mut store, "watched", "done");
        settle(&mut store, "opt-out", "cancelled");

        assert_eq!(
            store
                .watcher_summary("watched", Some("other-planner"))
                .unwrap(),
            (0, false)
        );
        assert_eq!(
            store.completion_notices("watched").unwrap(),
            vec![
                crate::CompletionNotice {
                    watcher: None,
                    retry: false,
                },
                crate::CompletionNotice {
                    watcher: Some("other-planner".into()),
                    retry: false,
                },
            ]
        );
        assert_eq!(
            store.completion_notices("opt-out").unwrap(),
            vec![crate::CompletionNotice {
                watcher: Some("other-planner".into()),
                retry: false,
            }]
        );
        assert!(
            !store
                .watch_task("watched", "late-planner", 20)
                .unwrap()
                .unwrap()
                .1
        );
        assert_eq!(store.completion_notices("watched").unwrap().len(), 2);

        store
            .set_completion_notice(
                "watched",
                Some("other-planner"),
                Some(false),
                None,
                &event("sent"),
            )
            .unwrap();
        assert_eq!(
            store.completion_notices("watched").unwrap(),
            vec![crate::CompletionNotice {
                watcher: None,
                retry: false,
            }]
        );
    }

    fn admit_batch(
        store: &mut Store,
        id: &str,
        brief: &str,
        origin_thread: Option<&str>,
    ) -> String {
        let mut batch_identity = identity(id);
        batch_identity.origin_thread = origin_thread.map(str::to_owned);
        let policy = nucleus_core::profiles::BatchPolicy {
            shards: 1,
            wave_size: 1,
            ..nucleus_core::profiles::BatchPolicy::default()
        };
        let manifest: nucleus_core::batch::Manifest = serde_json::from_value(json!({
            "version": 1,
            "items": [{ "id": "item-0", "payload": {} }]
        }))
        .unwrap();
        let assignment = manifest.partition(policy.shards).unwrap();
        let admission = crate::batch::Admission {
            policy,
            manifest,
            assignment,
        };
        let task = Task::new(batch_identity, brief.into(), None);
        store
            .create_with_facts(
                &task,
                &event("admitted"),
                TaskAdmissionFacts {
                    batch: Some(&admission),
                    ..TaskAdmissionFacts::default()
                },
            )
            .unwrap();
        let shards = store.batch_execution_ids(id).unwrap();
        assert_eq!(shards.len(), 1);
        shards.into_iter().next().unwrap()
    }

    fn close_batch_shard(store: &mut Store, shard_id: &str) {
        let row = store.row(shard_id).unwrap().unwrap();
        let mut done = row.task.clone();
        assert!(done.set_batch_phase(nucleus_core::Phase::Done));
        save(store, &row, &done, &event("shard_done"));
    }

    #[test]
    fn batch_closeout_preserves_explicit_watchers() {
        let (_home, mut store) = fixture();

        // Opt-out batch with an origin thread: explicitly registering the origin thread as a
        // watcher must still produce a completion notice alongside other explicit watchers.
        let opt_out_shard = admit_batch(&mut store, "batch-opt-out", OFF, Some("origin-planner"));
        assert!(
            store
                .watch_task("batch-opt-out", "origin-planner", 10)
                .unwrap()
                .unwrap()
                .1
        );
        assert!(
            store
                .watch_task("batch-opt-out", "other-planner", 11)
                .unwrap()
                .unwrap()
                .1
        );
        close_batch_shard(&mut store, &opt_out_shard);
        assert_eq!(
            store.completion_notices("batch-opt-out").unwrap(),
            vec![
                crate::CompletionNotice {
                    watcher: Some("origin-planner".into()),
                    retry: false,
                },
                crate::CompletionNotice {
                    watcher: Some("other-planner".into()),
                    retry: false,
                },
            ]
        );
        assert_eq!(
            store
                .watcher_summary("batch-opt-out", Some("origin-planner"))
                .unwrap(),
            (0, false)
        );

        // Opt-in batch with an origin thread: origin gets one notice (watcher: None) and other
        // explicit watchers get theirs without duplicating origin.
        let opt_in_shard = admit_batch(&mut store, "batch-opt-in", PLAIN, Some("origin-planner"));
        assert!(
            store
                .watch_task("batch-opt-in", "origin-planner", 12)
                .unwrap()
                .unwrap()
                .1
        );
        assert!(
            store
                .watch_task("batch-opt-in", "other-planner", 13)
                .unwrap()
                .unwrap()
                .1
        );
        close_batch_shard(&mut store, &opt_in_shard);
        assert_eq!(
            store.completion_notices("batch-opt-in").unwrap(),
            vec![
                crate::CompletionNotice {
                    watcher: None,
                    retry: false,
                },
                crate::CompletionNotice {
                    watcher: Some("other-planner".into()),
                    retry: false,
                },
            ]
        );

        // Opt-in batch with no origin thread still records the project-planner notice and every
        // explicit watcher, matching ordinary task closeout.
        let no_origin_shard = admit_batch(&mut store, "batch-no-origin", PLAIN, None);
        assert!(
            store
                .watch_task("batch-no-origin", "other-planner", 14)
                .unwrap()
                .unwrap()
                .1
        );
        close_batch_shard(&mut store, &no_origin_shard);
        assert_eq!(
            store.completion_notices("batch-no-origin").unwrap(),
            vec![
                crate::CompletionNotice {
                    watcher: None,
                    retry: false,
                },
                crate::CompletionNotice {
                    watcher: Some("other-planner".into()),
                    retry: false,
                },
            ]
        );
    }

    #[test]
    fn upgrading_schema_16_preserves_existing_acp_credentials() {
        let (home, mut store) = fixture();
        store
            .create_with_facts(
                &Task::new(identity("legacy-session"), PLAIN.into(), None),
                &event("admitted"),
                TaskAdmissionFacts::default(),
            )
            .unwrap();
        drop(store);

        let root = home.path().canonicalize().unwrap().join("engine");
        let db = rusqlite::Connection::open(root.join("data/databases/engine.sqlite")).unwrap();
        db.execute("ALTER TABLE acp_sessions DROP COLUMN controller_thread", [])
            .unwrap();
        db.execute(
            "INSERT INTO acp_sessions (task_id, reader, writer, controller) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params!["legacy-session", [1_u8; 32], [2_u8; 32], [3_u8; 32]],
        )
        .unwrap();
        db.execute_batch(
            "DROP TABLE batch_wave_receipts; DROP TABLE batch_executions; DROP TABLE batch_items; DROP TABLE batch_shards; DROP TABLE batch_configs;",
        )
        .unwrap();
        db.pragma_update(None, "user_version", 16).unwrap();
        drop(db);

        let reopened = crate::settings::test_store(&root);
        let session = reopened.acp_session("legacy-session").unwrap().unwrap();
        assert_eq!(session.reader, [1; 32]);
        assert_eq!(session.writer, Some([2; 32]));
        assert_eq!(session.controller, [3; 32]);
        assert!(session.controller_thread.is_none());
    }
    #[test]
    fn batch_schema_upgrades_version_18_without_losing_data() {
        let (home, mut store) = fixture();
        let task = Task::new(identity("pre-batch"), PLAIN.into(), None);
        store
            .create_with_facts(&task, &event("admitted"), TaskAdmissionFacts::default())
            .unwrap();
        store.connection.execute_batch("DROP TABLE batch_wave_receipts; DROP TABLE batch_executions; DROP TABLE batch_items; DROP TABLE batch_shards; DROP TABLE batch_configs; PRAGMA user_version = 18;").unwrap();
        drop(store);
        let root = home.path().canonicalize().unwrap().join("engine");
        let reopened = test_store(&root);
        assert_eq!(
            reopened
                .row("pre-batch")
                .unwrap()
                .unwrap()
                .task
                .brief()
                .text,
            PLAIN
        );
        assert!(reopened.batch_config("pre-batch").unwrap().is_none());
        assert_eq!(
            reopened
                .connection
                .pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
                .unwrap(),
            super::SCHEMA_VERSION
        );
    }

    #[test]
    fn mcp_tokens_upgrade_and_lifecycle() {
        let (home, store) = fixture();
        store
            .connection
            .execute("CREATE TABLE migration_evidence (value TEXT)", [])
            .unwrap();
        store
            .connection
            .execute("INSERT INTO migration_evidence VALUES ('preserved')", [])
            .unwrap();
        store
            .connection
            .execute_batch("DROP TABLE batch_wave_receipts; DROP TABLE batch_executions; DROP TABLE batch_items; DROP TABLE batch_shards; DROP TABLE batch_configs; DROP TABLE mcp_tokens; PRAGMA user_version = 17;")
            .unwrap();
        drop(store);
        let root = home.path().canonicalize().unwrap().join("engine");
        let store = crate::settings::test_store(&root);
        let evidence: String = store
            .connection
            .query_row("SELECT value FROM migration_evidence", [], |r| r.get(0))
            .unwrap();
        assert_eq!(evidence, "preserved");
        let created = store.create_mcp_token("  client  ", 1).unwrap();
        assert_eq!(created.metadata.name, "client");
        assert!(store.create_mcp_token("client", 2).is_err());
        let listed = serde_json::to_string(&store.list_mcp_tokens().unwrap()).unwrap();
        assert!(!listed.contains(&created.token));
        assert!(!listed.contains("hash"));
        assert!(
            store
                .authenticate_mcp_token("unknown", 3)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .authenticate_mcp_token(&created.token, 4)
                .unwrap()
                .unwrap()
                .last_used_at_ms,
            Some(4)
        );
        assert_eq!(
            store
                .revoke_mcp_token("client", 5)
                .unwrap()
                .unwrap()
                .revoked_at_ms,
            Some(5)
        );
        assert!(
            store
                .authenticate_mcp_token(&created.token, 6)
                .unwrap()
                .is_none()
        );
        assert!(store.create_mcp_token("client", 7).is_ok());
    }

    #[test]
    fn test_store_relaxes_sqlite_synchronous_while_production_keeps_default() {
        let (_home, store) = fixture();
        let test_sync: i64 = store
            .connection
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();
        assert_eq!(test_sync, 0, "test store should use synchronous=OFF");

        let (_prod_home, prod_store) = nucleus_core::durability::with_fsync_enforced(fixture);
        let prod_sync: i64 = prod_store
            .connection
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();
        assert_eq!(
            prod_sync, 2,
            "production store must keep default synchronous=FULL"
        );
    }
}
