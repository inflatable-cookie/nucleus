//! The Rust engine's independent `SQLite` database.

#![cfg_attr(
    not(test),
    warn(clippy::unwrap_used, clippy::allow_attributes, clippy::unreachable)
)]

mod allowance;
mod backups;
mod barge;
pub mod batch;
mod board_state;
pub use board_state::{BoardTimes, CardHead};
mod check_rerun;
mod checkout_cleanup;
mod checkout_path;
pub use checkout_cleanup::{
    CheckoutCleanup, CheckoutObject, CleanupDisposition, CleanupRecord, CleanupResolution,
};
mod completion_notices;
mod dependencies;
mod events;
mod github_accounts;
mod housekeeping;
mod idle;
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
mod scheduler;
mod schema;
mod settings;
mod settings_decode;
mod settings_domains;
mod task_rows;
mod tells;
mod titles;
mod usage;
mod volume;

use std::collections::BTreeMap;

use nucleus_core::{Identity, Phase, Role, Task, profiles::RotationCounts};
use rusqlite::{
    Connection, OptionalExtension, Row, Transaction, TransactionBehavior, named_params, params,
};
use serde_json::{Value, json};

pub use allowance::{Allowance, AllowanceExtension, AllowanceObservation, AllowanceView};
pub use check_rerun::{
    CheckRerunBinding, CheckRerunBlock, CheckRerunClaim, CheckRerunRecord, MAX_PRE_START_RERUNS,
    RERUN_SPACING_MS, RunnerReruns,
};
pub use completion_notices::CompletionNotice;
pub use dependencies::{
    Dependencies, DependencyClock, DependencyEdit, PrerequisiteRelease, PrerequisiteWait,
};
pub use events::{CriticalReviewFallback, Event, EventDraft, UNPREPARED_CHILD_LAUNCH};
pub use github_accounts::{GITHUB_HOST, GitHubAccount, GitHubAccountSettings};
pub use housekeeping::PruneOwners;
pub use idle::IdleSegment;
pub use merge_attempt::{
    MERGE_RETRY_AUTHORIZED, MergeAnswer, MergeAttempts, MergeBinding, MergeBlock, MergeClaim,
    MergeRetryClearance, MergeRetryQuestion,
};
pub use parent_delivery::{ParentDelivery, ParentResult};
pub use planner_actions::{ActionOutcome, PlannerAction, PlannerActionIntent};
pub use project_events::{ProjectAction, ProjectAudit, ProjectEvent};
pub use review_publication::{ReviewIntent, ReviewPublication, ReviewPublicationOutcome};
pub use scheduler::{DispatchSeed, RepositoryOccupancy, SlotOccupancy, TaskSeed};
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

pub(crate) use events::append;
#[cfg(test)]
use housekeeping::ARCHIVE_DUE;
#[cfg(test)]
use scheduler::{ACTIVE_DUE, SLOT_CANDIDATES};
pub(crate) use schema::{APPLICATION_ID, DATABASE_FILE, OLDEST_UPGRADABLE_SCHEMA};
pub use schema::{SCHEMA_VERSION, database_schema_version};

/// Task ids per `listed_rows` statement, below `SQLite`'s bound-variable limit.
const LISTED_ROWS_PER_QUERY: usize = 100;
const TASK_COLUMNS: &str = "id, reference, repository, base, entry, brief, phase, threads, run, pr, verdict, attempts, question, hold, origin_thread, report_task, work_continuation, queue_priority, merge_hold";
const BATCH_LIFECYCLE: &str = "(EXISTS (SELECT 1 FROM batch_configs WHERE task_id = tasks.id)
    OR EXISTS (SELECT 1 FROM batch_executions WHERE execution_id = tasks.id)) AS batch_lifecycle";
const PAPERCUT_TITLE: &str = "(SELECT CASE WHEN json_valid(i.snapshot) THEN
    CASE WHEN json_extract(i.snapshot, '$.kind')='papercut' AND json_type(i.snapshot, '$.title')='text'
    THEN json_extract(i.snapshot, '$.title') END END
    FROM planning_task_sources s JOIN planning_items i ON i.project=s.project AND i.id=s.item_id
    WHERE s.task_id=tasks.id) AS papercut_title";
const PUBLIC_NUMBER: &str =
    "(SELECT number FROM task_numbers WHERE task_id = tasks.id) AS public_number";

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
    #[error("{0}")]
    PlanningInput(&'static str),
    #[error("lane {key} version {version} is not retained")]
    LaneVersionNotRetained { key: String, version: u64 },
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
    #[error("membership_conflict: lane {lane} is active in milestone {milestone}")]
    MilestoneMembershipConflict { lane: String, milestone: String },
    #[error("{0}")]
    MilestoneRule(&'static str),
    #[error("{0}")]
    MilestoneInput(&'static str),
    #[error("pinned baseline lane {key} version {version} is no longer available")]
    BaselineUnavailable { key: String, version: u64 },
    #[error("planning record conflicts with the current state")]
    PlanningConflict,
    #[error("Resolve the project's checkout cleanup obligations before removing it.")]
    ProjectCleanupPending,
    #[error(
        "This reply would continue a fast reply loop with {0}. Wait a few minutes or ask the operator."
    )]
    TellReplyLoop(String),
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

    /// Read a task with the exact version required for compare-and-set.
    /// # Errors
    /// Returns an error if the row cannot be read or decoded.
    pub fn row(&self, id: &str) -> Result<Option<TaskRow>, StoreError> {
        read_task_row(&self.connection, id)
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
    if let Some(report) = task.report_task() {
        planning::verify_report_baselines(tx, report)?;
    }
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
    if update && !task.phase().is_terminal() {
        // Reopening a terminal task whose reused folder was later claimed by
        // another task (active or already finished) releases the stale path so
        // it goes through the normal free-name proof and owner claim.
        tx.execute(
            "UPDATE tasks SET checkout_path = NULL
             WHERE id = ?1 AND phase IN ('done', 'cancelled') AND checkout_path IS NOT NULL
               AND (
                   EXISTS (
                       SELECT 1 FROM checkout_path_owners owner
                       WHERE owner.path = tasks.checkout_path AND owner.task_id <> ?1
                   )
                   OR EXISTS (
                       SELECT 1 FROM tasks other
                       WHERE other.id <> ?1 AND other.checkout_path = tasks.checkout_path
                         AND other.phase NOT IN ('done', 'cancelled')
                   )
               )",
            [&identity.id],
        )?;
    }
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

    include!("../tests/support/legacy_milestone_schema.rs");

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
        restore_legacy_milestone_tables(&store.connection);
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
            "DROP TABLE batch_wave_receipts; DROP TABLE batch_executions; DROP TABLE batch_items; DROP TABLE batch_shards; DROP TABLE batch_configs; DROP TABLE milestone_lanes; DROP TABLE milestones;",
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
        store.connection.execute_batch("DROP TABLE batch_wave_receipts; DROP TABLE batch_executions; DROP TABLE batch_items; DROP TABLE batch_shards; DROP TABLE batch_configs; DROP TABLE milestone_lanes; DROP TABLE milestones; PRAGMA user_version = 18;").unwrap();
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
            .execute_batch("DROP TABLE batch_wave_receipts; DROP TABLE batch_executions; DROP TABLE batch_items; DROP TABLE batch_shards; DROP TABLE batch_configs; DROP TABLE milestone_lanes; DROP TABLE milestones; DROP TABLE mcp_tokens; PRAGMA user_version = 17;")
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
