//! Scheduler backstop scans, slot occupancy, and dispatch recency queries.

use std::collections::BTreeMap;

use nucleus_core::{
    QueuePriority,
    profiles::{BriefPolicy, Slots, TaskWeight},
};
use rusqlite::{Row, params};

use crate::{Store, StoreError};

pub(crate) const ACTIVE_DUE: &str = "WITH cursor AS (SELECT coalesce((SELECT rowid FROM tasks WHERE id = ?2), 0) AS seq),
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
pub(crate) const SLOT_CANDIDATES: &str = "SELECT t.id, 32 * coalesce(parent.rowid,t.rowid) + coalesce(e.shard_index,0), 0, t.queue_priority,
    CASE WHEN json_type(t.brief, '$.text') = 'text' THEN json_extract(t.brief, '$.text') END
    FROM tasks t INDEXED BY slot_candidate_tasks
    LEFT JOIN batch_executions e ON e.execution_id=t.id
    LEFT JOIN tasks parent ON parent.id=e.task_id
    WHERE t.phase IN ('queued', 'working', 'reviewing') AND t.hold IS NULL AND t.question IS NULL
      AND (t.run IS NULL OR json_extract(t.run, '$.last_send_at_ms') IS NULL)
      AND t.id NOT IN (SELECT task_id FROM batch_configs)
    ORDER BY 2";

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

impl Store {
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

    /// Sent, reported runs that still owe a handoff or a nonterminal stop.
    /// # Errors
    /// Returns an error if the active task index cannot be read.
    pub fn reported_run_ids(&self) -> Result<Vec<String>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT id FROM tasks INDEXED BY active_backstop_tasks
             WHERE (phase NOT IN ('done','cancelled') OR run IS NOT NULL) = 1
               AND phase NOT IN ('done','cancelled') AND run IS NOT NULL
               AND json_extract(run, '$.last_send_at_ms') IS NOT NULL
               AND json_type(run, '$.report') = 'object'",
        )?;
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
    ) -> Result<Vec<(String, String, Option<std::path::PathBuf>)>, StoreError> {
        let repositories = serde_json::to_string(repositories)?;
        let mut query = self.connection.prepare_cached(
            "SELECT id, repository, checkout_path FROM tasks
             WHERE id <> ?1 AND phase NOT IN ('done', 'cancelled')
             AND id NOT IN (SELECT task_id FROM batch_configs)
             AND EXISTS (SELECT 1 FROM json_each(?2) AS route
                 WHERE tasks.repository = route.value COLLATE NOCASE)",
        )?;
        let rows = query.query_map(params![except, repositories], |row| {
            let recorded: Option<String> = row.get(2)?;
            Ok((
                row.get(0)?,
                row.get(1)?,
                recorded.map(std::path::PathBuf::from),
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}
