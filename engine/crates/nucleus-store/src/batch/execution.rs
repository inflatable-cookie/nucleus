//! The standard lifecycle's internal execution keys and transactional wave receipts.

use nucleus_core::{
    Head, Phase, Question, Review, Run, Task,
    batch::{ItemOutcome, ShardPhase, aggregate_phase},
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use std::path::Path;

use super::{Item, Store, StoreError};
use crate::{EventDraft, TaskRow, append, decode_error, load, one_row, persist};

#[derive(Debug, Clone)]
pub struct Execution {
    pub id: String,
    pub task: String,
    pub index: i64,
    pub phase: ShardPhase,
    pub base_head: Option<Head>,
    pub head: Option<Head>,
    pub reviewed_head: Option<Head>,
    pub reviewed_wave: i64,
    pub sweep_started: bool,
    pub wave: i64,
    pub resume_wave: bool,
    pub waves_since_rotation: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WavePage {
    pub version: u8,
    pub task_id: String,
    pub reference: String,
    pub shard_index: i64,
    pub shard_count: i64,
    pub wave_number: i64,
    pub is_exception_sweep: bool,
    pub base_head: Head,
    pub prev_wave_head: Head,
    pub completed_in_wave: Vec<WaveItem>,
    pub items: Vec<WaveItem>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaveItem {
    ordinal: i64,
    pub id: String,
    shard_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload: Option<serde_json::Value>,
    prior_attempts: i64,
    prior_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit_sha: Option<String>,
}

impl WaveItem {
    fn from_item(item: Item, settled: bool) -> Self {
        Self {
            ordinal: item.ordinal,
            id: item.id,
            shard_key: item.shard_key,
            payload: Some(item.payload),
            prior_attempts: item.attempts,
            prior_note: item.note,
            state: settled.then_some(item.state),
            commit_sha: item.commit_sha,
        }
    }
}

#[derive(Serialize)]
pub struct ShardSummary {
    done: i64,
    exceptions: Vec<ShardException>,
}

#[derive(Debug, Serialize)]
pub struct ShardException {
    pub id: String,
    pub state: String,
    pub reason: Option<String>,
    pub attempts: i64,
}

pub struct ItemResult<'a> {
    pub outcome: ItemOutcome<'a>,
    pub head: &'a Head,
}

#[derive(Clone, Copy)]
pub enum WaveChange<'a> {
    Lease {
        page: &'a WavePage,
        checkout: &'a Path,
        fresh_worker: bool,
    },
    Report {
        head: &'a Head,
        items: &'a [ItemResult<'a>],
    },
    Reconcile {
        head: &'a Head,
        items: &'a [ItemResult<'a>],
        release: bool,
        complete: bool,
    },
    Review(Review),
    StartSweep,
    Publish,
}

pub(crate) fn execution(db: &Connection, id: &str) -> Result<Option<Execution>, StoreError> {
    Ok(db.query_row(
        "SELECT execution_id, e.task_id, e.shard_index, phase, base_head, head, current_wave, waves_since_rotation, resume_wave, reviewed_head, reviewed_wave, sweep_started
          FROM batch_executions e JOIN batch_shards s USING (task_id, shard_index) WHERE execution_id=?1",
        [id],
        |row| {
            Ok(Execution {
                id: row.get(0)?,
                task: row.get(1)?,
                index: row.get(2)?,
                phase: decode_text(row, 3)?,
                base_head: head_column(row, 4)?,
                head: head_column(row, 5)?,
                wave: row.get(6)?,
                waves_since_rotation: row.get(7)?,
                resume_wave: row.get(8)?,
                reviewed_head: head_column(row, 9)?,
                reviewed_wave: row.get(10)?,
                sweep_started: row.get(11)?,
            })
        },
    ).optional()?)
}

fn head_column(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<Head>> {
    row.get::<_, Option<String>>(index)?
        .map(|head| {
            head.parse().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .transpose()
}

fn decode_text<T: for<'a> Deserialize<'a>>(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<T> {
    serde_json::from_value(serde_json::Value::String(row.get(index)?))
        .map_err(|error| decode_error(index, error))
}

fn phase_text(phase: ShardPhase) -> Result<String, StoreError> {
    Ok(serde_json::from_value(serde_json::to_value(phase)?)?)
}

pub(crate) fn start_executions(
    tx: &Transaction<'_>,
    task: &Task,
    at: i64,
) -> Result<(), StoreError> {
    let id = &task.identity().id;
    let count = tx.query_row(
        "SELECT shard_count FROM batch_configs WHERE task_id=?1",
        [id],
        |row| row.get(0),
    )?;
    crate::allowance::scale_batch(tx, id, count)?;

    let mut query = tx.prepare(
        "SELECT shard_index, branch FROM batch_shards s WHERE task_id=?1 AND NOT EXISTS
          (SELECT 1 FROM batch_executions e WHERE e.task_id=s.task_id AND e.shard_index=s.shard_index)
          ORDER BY shard_index",
    )?;
    let shards = query.query_map([id], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    for shard in shards {
        let (index, branch) = shard?;
        let worker_id = branch
            .strip_prefix("ns-")
            .ok_or(StoreError::PlanningInput)?;
        let mut identity = task.identity().clone();
        worker_id.clone_into(&mut identity.id);
        worker_id.clone_into(&mut identity.reference);
        let mut worker = Task::new(identity, task.brief().text.clone(), None);
        worker.inherit_batch_controls(task);
        persist(tx, &worker, false)?;
        tx.execute(
            "INSERT INTO batch_executions (execution_id,task_id,shard_index) VALUES (?1,?2,?3)",
            params![worker_id, id, index],
        )?;
        append(
            tx,
            worker_id,
            &EventDraft {
                at,
                kind: "batch_shard_admitted".into(),
                detail: index.to_string(),
            },
        )?;
    }
    Ok(())
}

pub(crate) fn propagate_controls(
    tx: &Transaction<'_>,
    parent: &Task,
    event: &EventDraft,
) -> Result<(), StoreError> {
    if parent.run().is_some() {
        return Ok(());
    }
    let mut query = tx.prepare("SELECT execution_id FROM batch_executions WHERE task_id=?1")?;
    let ids = query.query_map([&parent.identity().id], |row| row.get::<_, String>(0))?;
    for id in ids {
        let id = id?;
        let mut worker = load(tx, &id)?.ok_or(StoreError::StaleTask)?.task;
        if worker.phase().is_terminal() {
            continue;
        }
        let prior = worker.clone();
        worker.inherit_batch_controls(parent);
        if worker != prior {
            persist(tx, &worker, true)?;
            if worker.phase() == Phase::Cancelled {
                tx.execute(
                    "UPDATE batch_shards SET phase='cancelled', run=(SELECT run FROM tasks WHERE id=?1), question=NULL, version=version+1
                     WHERE (task_id, shard_index)=(SELECT task_id, shard_index FROM batch_executions WHERE execution_id=?1)",
                    [&id],
                )?;
            }
            append(
                tx,
                &id,
                &EventDraft {
                    at: event.at,
                    kind: "batch_parent_control".into(),
                    detail: String::new(),
                },
            )?;
        }
    }
    Ok(())
}

pub(crate) fn save_execution(
    tx: &Transaction<'_>,
    shard: &Execution,
    prior: &Task,
    task: &Task,
    event: &EventDraft,
    change: Option<WaveChange<'_>>,
) -> Result<(), StoreError> {
    if let Some(change) = change {
        apply_wave(tx, shard, task, event, change)?;
    }
    if let Some(run) = task.run().filter(|run| run.revoked()) {
        tx.execute(
            "DELETE FROM batch_wave_receipts WHERE execution_id=?1 AND instance=?2",
            params![shard.id, run.launch().instance],
        )?;
    }
    let guided_retry = matches!(prior.question(), Some(Question::BatchExceptions { .. }))
        && task.question().is_none()
        && task.work_instruction().is_some()
        && event.kind == "batch_exception_retry";
    if guided_retry {
        start_sweep(tx, shard)?;
    }
    let phase = match change {
        Some(WaveChange::Review(Review::Approve)) => ShardPhase::Working,
        Some(WaveChange::Review(Review::Changes)) => ShardPhase::WaveChanges,
        Some(WaveChange::Publish) => ShardPhase::PrPublishing,
        _ if task.wave_review_head().is_some() => ShardPhase::WaveReviewing,
        _ if guided_retry => ShardPhase::Working,
        _ => shard.phase.after_task_phase(task.phase()),
    };
    let pr_head = task.pull_request().map(|pr| pr.head.as_str());
    let pr_lifecycle = !matches!(
        phase,
        ShardPhase::Working
            | ShardPhase::WaveChanges
            | ShardPhase::WaveReviewing
            | ShardPhase::PrPublishing
    );
    let observed_pr = pr_lifecycle || prior.pull_request() != task.pull_request();
    let invalidate = (pr_lifecycle && event.kind == "batch_force_pr_review")
        || (observed_pr
            && shard
                .reviewed_head
                .as_ref()
                .is_some_and(|head| pr_head.is_some_and(|pr_head| pr_head != head.as_str())));
    tx.execute(
        "UPDATE batch_shards SET phase=?2,
         threads=(SELECT threads FROM tasks WHERE id=?1), run=(SELECT run FROM tasks WHERE id=?1),
         pr=(SELECT pr FROM tasks WHERE id=?1), verdict=(SELECT verdict FROM tasks WHERE id=?1),
         attempts=(SELECT attempts FROM tasks WHERE id=?1), question=(SELECT question FROM tasks WHERE id=?1),
         work_continuation=(SELECT work_continuation FROM tasks WHERE id=?1),
         head=coalesce(?3, head),
         reviewed_head=CASE WHEN ?4 THEN NULL ELSE reviewed_head END,
         version=version+1
         WHERE (task_id,shard_index)=(SELECT task_id,shard_index FROM batch_executions WHERE execution_id=?1)",
        params![shard.id, phase_text(phase)?, pr_head.filter(|_| pr_lifecycle), invalidate],
    )?;
    refresh_parent(tx, shard, phase, event)
}

fn apply_wave(
    tx: &Transaction<'_>,
    shard: &Execution,
    task: &Task,
    event: &EventDraft,
    change: WaveChange<'_>,
) -> Result<(), StoreError> {
    match change {
        WaveChange::Lease {
            page,
            checkout,
            fresh_worker,
        } => {
            lease_wave(tx, shard, page, (checkout, fresh_worker), event.at)?;
        }
        WaveChange::Report { head, items } => {
            write_results(tx, shard, event.at, head, items)?;
            if Some(head) == shard.base_head.as_ref() {
                let failures: Vec<_> = items
                    .iter()
                    .filter_map(|item| match item.outcome {
                        ItemOutcome::Failed(failure) => Some(failure),
                        _ => None,
                    })
                    .collect();
                if !failures.is_empty() {
                    append(tx, &shard.task, &EventDraft {
                        at: event.at,
                        kind: "batch_wave_failures".into(),
                        detail: serde_json::json!({"shard": shard.index, "wave": shard.wave, "failed": failures}).to_string(),
                    })?;
                }
            }
            let run = task.run().ok_or(StoreError::StaleTask)?;
            tx.execute(
                "INSERT INTO batch_wave_receipts VALUES (?1,?2,?3)",
                params![shard.id, run.launch().instance, serde_json::to_string(run)?],
            )?;
        }
        WaveChange::Reconcile {
            head,
            items,
            release,
            complete,
        } => {
            tx.execute(
                "UPDATE batch_executions SET resume_wave=?2 WHERE execution_id=?1",
                params![shard.id, !release && !complete],
            )?;
            write_results(tx, shard, event.at, head, items)?;
            if release {
                tx.execute(
                    "UPDATE batch_items SET state=CASE WHEN ?5 THEN 'failed' ELSE 'pending' END,
                     sweep_eligible=?5,wave_number=NULL,updated_at_ms=?4
                     WHERE task_id=?1 AND shard_index=?2 AND wave_number=?3 AND state='leased'",
                    params![
                        shard.task,
                        shard.index,
                        shard.wave,
                        event.at,
                        shard.sweep_started
                    ],
                )?;
            }
            if complete {
                tx.execute(
                    "UPDATE batch_shards SET waves_since_rotation=waves_since_rotation+1
                     WHERE task_id=?1 AND shard_index=?2",
                    params![shard.task, shard.index],
                )?;
            }
        }
        WaveChange::Review(decision) => {
            let approved = decision == Review::Approve;
            tx.execute(
                "UPDATE batch_items SET state=?4, updated_at_ms=?5
                 WHERE task_id=?1 AND shard_index=?2 AND wave_number=?3 AND state='done'",
                params![
                    shard.task,
                    shard.index,
                    shard.wave,
                    if approved { "approved" } else { "leased" },
                    event.at
                ],
            )?;
            if approved {
                tx.execute(
                    "UPDATE batch_shards SET reviewed_head=head, reviewed_wave=current_wave WHERE task_id=?1 AND shard_index=?2",
                    params![shard.task, shard.index],
                )?;
            }
            tx.execute(
                "UPDATE batch_executions SET resume_wave=?2 WHERE execution_id=?1",
                params![shard.id, !approved],
            )?;
        }
        WaveChange::StartSweep => start_sweep(tx, shard)?,
        WaveChange::Publish => {}
    }
    Ok(())
}

fn lease_wave(
    tx: &Transaction<'_>,
    shard: &Execution,
    page: &WavePage,
    (checkout, fresh_worker): (&Path, bool),
    at: i64,
) -> Result<(), StoreError> {
    if page.shard_index != shard.index || page.task_id != shard.task {
        return Err(StoreError::StaleTask);
    }
    if page.wave_number != shard.wave {
        if page.wave_number != shard.wave + 1 || page.items.is_empty() {
            return Err(StoreError::StaleTask);
        }
        for item in &page.items {
            one_row(tx.execute(
                        "UPDATE batch_items SET state='leased',sweep_eligible=0,wave_number=?4,updated_at_ms=?5
                         WHERE task_id=?1 AND shard_index=?2 AND item_id=?3
                         AND ((?6 AND state='failed' AND sweep_eligible=1) OR (NOT ?6 AND state='pending'))",
                        params![shard.task, shard.index, item.id, page.wave_number, at, shard.sweep_started],
                    )?)?;
        }
    }
    one_row(tx.execute(
        "UPDATE batch_shards SET current_wave=?3,base_head=coalesce(base_head,?4),
                 head=coalesce(head,?5),worktree_path=?6,
                 waves_since_rotation=CASE WHEN ?7 THEN 0 ELSE waves_since_rotation END
                 WHERE task_id=?1 AND shard_index=?2",
        params![
            shard.task,
            shard.index,
            page.wave_number,
            page.base_head.as_str(),
            page.prev_wave_head.as_str(),
            checkout.to_str().ok_or(StoreError::PlanningInput)?,
            fresh_worker
        ],
    )?)?;
    Ok(())
}

fn start_sweep(tx: &Transaction<'_>, shard: &Execution) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE batch_shards SET sweep_started=1 WHERE task_id=?1 AND shard_index=?2",
        params![shard.task, shard.index],
    )?;
    tx.execute(
        "UPDATE batch_items SET sweep_eligible=1 WHERE task_id=?1 AND shard_index=?2 AND state='failed'",
        params![shard.task, shard.index],
    )?;
    Ok(())
}

fn write_results(
    tx: &Transaction<'_>,
    shard: &Execution,
    at: i64,
    head: &Head,
    results: &[ItemResult<'_>],
) -> Result<(), StoreError> {
    for result in results {
        let (state, note, attempts) = match result.outcome {
            ItemOutcome::Done(_) => ("done", None, 0),
            ItemOutcome::Skipped(item) => ("skipped", Some(&item.reason), 0),
            ItemOutcome::Failed(item) => ("failed", Some(&item.reason), 1),
        };
        one_row(tx.execute(
            "UPDATE batch_items SET state=?5,note=?6,attempts=attempts+?7,commit_sha=?8,updated_at_ms=?9
             WHERE task_id=?1 AND shard_index=?2 AND wave_number=?3 AND item_id=?4 AND state='leased'",
            params![shard.task,shard.index,shard.wave,result.outcome.id(),state,note,attempts,result.head.as_str(),at],
        )?)?;
    }
    tx.execute(
        "UPDATE batch_shards SET head=?3 WHERE task_id=?1 AND shard_index=?2",
        params![shard.task, shard.index, head.as_str()],
    )?;
    Ok(())
}

fn refresh_parent(
    tx: &Transaction<'_>,
    shard: &Execution,
    shard_phase: ShardPhase,
    event: &EventDraft,
) -> Result<(), StoreError> {
    let mut query =
        tx.prepare("SELECT phase FROM batch_shards WHERE task_id=?1 ORDER BY shard_index")?;
    let phases: Vec<_> = query
        .query_map([&shard.task], |row| decode_text(row, 0))?
        .collect::<Result<_, _>>()?;
    let phase = aggregate_phase(&phases);
    let mut parent = load(tx, &shard.task)?.ok_or(StoreError::StaleTask)?.task;
    if !parent.phase().is_terminal() && parent.phase() != phase {
        let previous = parent.phase();
        if !parent.set_batch_phase(phase) {
            return Err(StoreError::StaleTask);
        }
        persist(tx, &parent, true)?;
        append(
            tx,
            &shard.task,
            &EventDraft {
                at: event.at,
                kind: "phase_transition".into(),
                detail: serde_json::json!({"from":previous,"to":phase}).to_string(),
            },
        )?;
        if phase.is_terminal() {
            crate::task_rows::forget(tx, &shard.task)?;
            tx.execute(
                "UPDATE acp_sessions SET writer=NULL WHERE task_id=?1",
                [&shard.task],
            )?;

            tx.execute(
                "INSERT OR IGNORE INTO completion_notices (task_id,recipient,retry)
                 SELECT task_id,thread,0 FROM task_watchers WHERE task_id=?1 AND (?2 IS NULL OR thread != ?2)",
                params![shard.task,parent.identity().origin_thread],
            )?;
            tx.execute("DELETE FROM task_watchers WHERE task_id=?1", [&shard.task])?;
            if Store::completion_notice_owed(&parent) && parent.identity().origin_thread.is_some() {
                tx.execute(
                    "INSERT OR IGNORE INTO completion_notices VALUES (?1,'',0)",
                    [&shard.task],
                )?;
            }
            append(
                tx,
                &shard.task,
                &EventDraft {
                    at: event.at,
                    kind: "entered_done".into(),
                    detail: String::new(),
                },
            )?;
        }
    }
    append(
        tx,
        &shard.task,
        &EventDraft {
            at: event.at,
            kind: "batch_shard_transition".into(),
            detail: serde_json::json!({"shard":shard.index,"phase":shard_phase,"aggregatePhase":phase,"event":event.kind})
                .to_string(),
        },
    )?;
    Ok(())
}

impl Store {
    /// # Errors
    /// Returns an error if the requested shard execution cannot be read.
    pub fn batch_execution(&self, id: &str) -> Result<Option<Execution>, StoreError> {
        execution(&self.connection, id)
    }

    /// # Errors
    /// Returns an error if the execution list cannot be read.
    pub fn batch_execution_ids(&self, parent: &str) -> Result<Vec<String>, StoreError> {
        let mut query = self.connection.prepare(
            "SELECT execution_id FROM batch_executions WHERE task_id=?1 ORDER BY shard_index",
        )?;
        Ok(query
            .query_map([parent], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    /// # Errors
    /// Returns an error if an admitted batch cannot be made runnable.
    pub fn enable_batch_executions(
        &mut self,
        parent: &Task,
        at: i64,
    ) -> Result<Vec<String>, StoreError> {
        let id = &parent.identity().id;
        let tx = self.write_transaction()?;
        if load(&tx, id)?.is_none_or(|row| row.task != *parent) {
            return Err(StoreError::StaleTask);
        }
        start_executions(&tx, parent, at)?;
        tx.commit()?;
        self.batch_execution_ids(id)
    }

    /// # Errors
    /// Returns an error if the bounded page cannot be read.
    pub fn read_wave(
        &self,
        shard: &Execution,
        pending: bool,
        limit: i64,
    ) -> Result<Vec<Item>, StoreError> {
        let filter = match (pending, shard.sweep_started) {
            (true, true) => "state='failed' AND sweep_eligible=1",
            (true, false) => "state='pending'",
            (false, _) => "wave_number=?4",
        };
        let mut query = self.connection.prepare(&format!(
            "SELECT {columns} FROM batch_items WHERE task_id=?1 AND shard_index=?2 AND {filter} ORDER BY ordinal LIMIT ?3",
            columns=super::ITEM_COLUMNS,
        ))?;
        let items = if pending {
            query.query_map(params![shard.task, shard.index, limit], super::read_item)?
        } else {
            query.query_map(
                params![shard.task, shard.index, limit, shard.wave],
                super::read_item,
            )?
        };
        Ok(items.collect::<Result<_, _>>()?)
    }

    /// # Errors
    /// Returns an error if the wave receipt cannot be decoded.
    pub fn wave_receipt(&self, id: &str, instance: &str) -> Result<Option<Run>, StoreError> {
        let json: Option<String> = self
            .connection
            .query_row(
                "SELECT run FROM batch_wave_receipts WHERE execution_id=?1 AND instance=?2",
                params![id, instance],
                |row| row.get(0),
            )
            .optional()?;
        Ok(json.map(|json| serde_json::from_str(&json)).transpose()?)
    }

    /// # Errors
    /// Returns an error if the shard's pending item count cannot be read.
    pub fn wave_has_pending(&self, shard: &Execution) -> Result<bool, StoreError> {
        Ok(self.connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM batch_items WHERE task_id=?1 AND shard_index=?2
             AND ((NOT ?3 AND state='pending') OR (?3 AND state='failed' AND sweep_eligible=1)))",
            params![shard.task, shard.index, shard.sweep_started],
            |row| row.get(0),
        )?)
    }

    /// # Errors
    /// Returns an error if the shard's failed items cannot be counted.
    pub fn shard_failed_count(&self, shard: &Execution) -> Result<i64, StoreError> {
        Ok(self.connection.query_row(
            "SELECT count(*) FROM batch_items WHERE task_id=?1 AND shard_index=?2 AND state='failed'",
            params![shard.task, shard.index],
            |row| row.get(0),
        )?)
    }

    /// Read one active exception question for the parent task's attention.
    ///
    /// # Errors
    /// Returns an error if the stored question cannot be read.
    pub fn batch_exception_question(&self, parent: &str) -> Result<Option<String>, StoreError> {
        Ok(self.connection.query_row(
            "SELECT json_extract(question,'$.question.batch_exceptions.prompt') FROM batch_shards
             WHERE task_id=?1 AND json_type(question,'$.question.batch_exceptions')='object'
             ORDER BY shard_index LIMIT 1",
            [parent], |row| row.get(0),
        ).optional()?)
    }

    /// Check whether the local watermark covers every completed item.
    ///
    /// # Errors
    /// Returns an error if the item's review state cannot be read.
    pub fn batch_has_unapproved_items(&self, shard: &Execution) -> Result<bool, StoreError> {
        Ok(self.connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM batch_items WHERE task_id=?1 AND shard_index=?2 AND (state IN ('pending','leased','done') OR sweep_eligible=1))",
            params![shard.task, shard.index],
            |row| row.get(0),
        )?)
    }

    /// Read the number of approved waves and recent summaries in wave order.
    ///
    /// # Errors
    /// Returns an error if review evidence cannot be read.
    pub fn batch_wave_approvals(
        &self,
        shard: &Execution,
    ) -> Result<(i64, Vec<(i64, String)>), StoreError> {
        let mut query = self.connection.prepare(
            "SELECT count(*) OVER (), json_extract(detail,'$.wave'), substr(json_extract(detail,'$.summary'),1,500)
             FROM events WHERE task_id=?1 AND kind='batch_wave_approved'
             ORDER BY sequence DESC LIMIT 12",
        )?;
        let mut count = 0;
        let mut summaries = Vec::new();
        for row in query.query_map([&shard.id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })? {
            let (total, wave, summary) = row?;
            count = total;
            summaries.push((wave, summary));
        }
        summaries.reverse();
        Ok((count, summaries))
    }

    /// Read remaining exceptions for planner attention and closeout.
    ///
    /// # Errors
    /// Returns an error if item outcomes cannot be read.
    pub fn batch_exceptions(
        &self,
        task: &str,
        shard: Option<i64>,
    ) -> Result<Vec<ShardException>, StoreError> {
        let mut query = self.connection.prepare(
            "SELECT item_id,state,note,attempts FROM batch_items WHERE task_id=?1
             AND (?2 IS NULL OR shard_index=?2) AND state IN ('skipped','failed') ORDER BY ordinal",
        )?;
        let rows = query.query_map(params![task, shard], |row| {
            Ok(ShardException {
                id: row.get(0)?,
                state: row.get(1)?,
                reason: row.get(2)?,
                attempts: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// # Errors
    /// Returns an error if the publication summary cannot be read.
    pub fn wave_summary(&self, shard: &Execution) -> Result<ShardSummary, StoreError> {
        let done = self.connection.query_row(
            "SELECT count(*) FROM batch_items WHERE task_id=?1 AND shard_index=?2 AND state IN ('done','approved')",
            params![shard.task, shard.index],
            |row| row.get(0),
        )?;
        Ok(ShardSummary {
            done,
            exceptions: self.batch_exceptions(&shard.task, Some(shard.index))?,
        })
    }
}

impl Execution {
    #[must_use]
    pub fn review_base(&self) -> Option<&Head> {
        self.reviewed_head.as_ref().or(self.base_head.as_ref())
    }

    /// # Errors
    /// Returns an error if the page has neither an observed nor recorded base.
    pub fn page(
        &self,
        parent: &TaskRow,
        shard_count: i64,
        initial: Option<Head>,
        pending: Vec<Item>,
        previous: Vec<Item>,
    ) -> Result<WavePage, StoreError> {
        let base_head = self
            .base_head
            .clone()
            .or(initial)
            .ok_or(StoreError::StaleTask)?;
        let resuming = self.resume_wave
            || previous.iter().any(|item| item.state == "leased")
            || pending.is_empty();
        let (completed, leased): (Vec<_>, Vec<_>) = previous
            .into_iter()
            .partition(|item| item.state != "leased");
        let (wave_number, items, completed_in_wave) = if resuming {
            (
                self.wave,
                leased,
                completed
                    .into_iter()
                    .map(|item| WaveItem::from_item(item, true))
                    .collect(),
            )
        } else {
            (self.wave + 1, pending, Vec::new())
        };
        Ok(WavePage {
            version: 1,
            task_id: self.task.clone(),
            reference: parent.reference().into_owned(),
            shard_index: self.index,
            shard_count,
            wave_number,
            is_exception_sweep: self.sweep_started,
            prev_wave_head: self.head.clone().unwrap_or_else(|| base_head.clone()),
            base_head,
            completed_in_wave,
            items: items
                .into_iter()
                .map(|item| WaveItem::from_item(item, false))
                .collect(),
        })
    }
}

impl Store {
    /// # Errors
    /// Returns an error if recorded shard launch history cannot be read.
    pub fn batch_first_launch(&self, id: &str) -> Result<bool, StoreError> {
        Ok(!self.connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM batch_executions e JOIN tasks t ON t.id=e.execution_id
             WHERE e.task_id=?1 AND (t.run IS NOT NULL OR coalesce(json_extract(t.threads,'$.launch_sequence'), 0) > 0))",
            [id], |row| row.get::<_,bool>(0),
        )?)
    }
}

pub(crate) fn charging(db: &Connection, id: &str) -> Result<bool, StoreError> {
    Ok(db.query_row(
        "SELECT EXISTS (
          SELECT 1 FROM batch_executions e JOIN tasks t ON t.id=e.execution_id
          WHERE e.task_id=?1 AND json_extract(run, '$.last_send_at_ms') IS NOT NULL
          AND json_extract(run, '$.revoked')=0
        )",
        [id],
        |row| row.get(0),
    )?)
}

impl Store {
    /// # Errors
    /// Returns an error if the shard run occupancy cannot be read.
    pub fn batch_charging(&self, id: &str) -> Result<bool, StoreError> {
        charging(&self.connection, id)
    }

    /// # Errors
    /// Returns an error if a recorded landing cannot be read.
    pub fn batch_landings(&self, id: &str) -> Result<Vec<Head>, StoreError> {
        let mut landings = Vec::new();
        for shard in self.batch_execution_ids(id)? {
            landings.extend(self.merge_commit(&shard)?);
        }
        Ok(landings)
    }
}
