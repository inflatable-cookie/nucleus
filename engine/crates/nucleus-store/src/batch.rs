//! Batch admission and durable item state.
use crate::{Store, StoreError};
use nucleus_core::{
    batch::Manifest,
    profiles::{BatchPolicy, BatchReviewMode},
};
use rusqlite::{Transaction, params};
use sha2::{Digest, Sha256};

pub struct Admission {
    pub policy: BatchPolicy,
    pub manifest: Manifest,
    pub assignment: Vec<usize>,
}

pub(super) fn insert(
    tx: &Transaction<'_>,
    task: &str,
    batch: &Admission,
    at: i64,
) -> Result<(), StoreError> {
    if !(1..=250).contains(&batch.policy.wave_size)
        || batch.policy.rotate_every_waves == Some(0)
        || batch
            .manifest
            .partition(batch.policy.shards)
            .map_err(|_| StoreError::PlanningInput(crate::planning::INVALID_PLANNING_INPUT))?
            != batch.assignment
    {
        return Err(StoreError::PlanningInput(
            crate::planning::INVALID_PLANNING_INPUT,
        ));
    }
    let shard_count = batch.assignment.iter().max().copied().unwrap_or(0) + 1;
    let digest = Sha256::digest(serde_json::to_vec(&batch.manifest)?);
    let review = match batch.policy.review_mode {
        BatchReviewMode::Final => "final",
        BatchReviewMode::Wave => "wave",
    };
    tx.execute(
        "INSERT INTO batch_configs VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            task,
            i64::try_from(shard_count)
                .map_err(|_| StoreError::PlanningInput(crate::planning::INVALID_PLANNING_INPUT))?,
            batch.policy.wave_size,
            batch.policy.rotate_every_waves,
            review,
            serde_json::to_string(&batch.policy.exception_sweep)?,
            digest.as_slice(),
            i64::try_from(batch.manifest.items.len())
                .map_err(|_| StoreError::PlanningInput(crate::planning::INVALID_PLANNING_INPUT))?
        ],
    )?;
    for index in 0..shard_count {
        tx.execute("INSERT INTO batch_shards (task_id, shard_index, phase, branch, threads) VALUES (?1,?2,'queued',?3,'{}')", params![task, i64::try_from(index).map_err(|_| StoreError::PlanningInput(crate::planning::INVALID_PLANNING_INPUT))?, format!("ns-{task}-s{index}")])?;
    }
    for (ordinal, (item, shard)) in batch
        .manifest
        .items
        .iter()
        .zip(&batch.assignment)
        .enumerate()
    {
        tx.execute("INSERT INTO batch_items (task_id,shard_index,ordinal,item_id,shard_key,payload,state,updated_at_ms) VALUES (?1,?2,?3,?4,?5,?6,'pending',?7)", params![task, i64::try_from(*shard).map_err(|_| StoreError::PlanningInput(crate::planning::INVALID_PLANNING_INPUT))?, i64::try_from(ordinal).map_err(|_| StoreError::PlanningInput(crate::planning::INVALID_PLANNING_INPUT))?, item.id, item.shard_key, serde_json::to_string(&item.payload)?, at])?;
    }
    Ok(())
}

impl Store {
    /// Check whether a task has a batch configuration.
    ///
    /// # Errors
    /// Returns an error if the database query fails.
    pub fn is_batch(&self, task: &str) -> Result<bool, StoreError> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM batch_configs WHERE task_id=?1)",
            [task],
            |row| row.get(0),
        )?)
    }
}

/// A durable item, including its most recent wave result.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub shard_index: i64,
    pub ordinal: i64,
    pub id: String,
    pub shard_key: Option<String>,
    pub payload: serde_json::Value,
    pub state: String,
    pub sweep_eligible: bool,
    pub wave_number: Option<i64>,
    pub commit_sha: Option<String>,
    pub note: Option<String>,
    pub attempts: i64,
    pub updated_at_ms: i64,
}

const ITEM_COLUMNS: &str = "shard_index,ordinal,item_id,shard_key,payload,state,sweep_eligible,wave_number,commit_sha,note,attempts,updated_at_ms";

fn read_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<Item> {
    let payload: String = row.get(4)?;
    Ok(Item {
        shard_index: row.get(0)?,
        ordinal: row.get(1)?,
        id: row.get(2)?,
        shard_key: row.get(3)?,
        payload: serde_json::from_str(&payload).map_err(|e| crate::decode_error(4, e))?,
        state: row.get(5)?,
        sweep_eligible: row.get(6)?,
        wave_number: row.get(7)?,
        commit_sha: row.get(8)?,
        note: row.get(9)?,
        attempts: row.get(10)?,
        updated_at_ms: row.get(11)?,
    })
}

impl Store {
    /// Read a shard's items in their original manifest order.
    ///
    /// # Errors
    /// Returns an error if the query or stored JSON is invalid.
    pub fn batch_items(&self, task: &str, shard: i64) -> Result<Vec<Item>, StoreError> {
        let mut statement = self.connection.prepare(&format!("SELECT {ITEM_COLUMNS} FROM batch_items WHERE task_id=?1 AND shard_index=?2 ORDER BY ordinal"))?;
        let rows = statement.query_map(params![task, shard], read_item)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Update a persisted item without changing its identity or input.
    ///
    /// # Errors
    /// Returns an error if the item is absent or the update fails.
    #[cfg(test)]
    pub fn update_batch_item(&mut self, task: &str, item: &Item) -> Result<(), StoreError> {
        crate::one_row(self.connection.execute("UPDATE batch_items SET state=?3,sweep_eligible=?4,wave_number=?5,commit_sha=?6,note=?7,attempts=?8,updated_at_ms=?9 WHERE task_id=?1 AND item_id=?2", params![task,item.id,item.state,item.sweep_eligible,item.wave_number,item.commit_sha,item.note,item.attempts,item.updated_at_ms])?)
    }
}

/// A shard's durable lifecycle state.
#[derive(Debug, Clone, PartialEq)]
pub struct Shard {
    pub index: i64,
    pub phase: String,
    pub worktree_path: Option<String>,
    pub branch: String,
    pub base_head: Option<String>,
    pub head: Option<String>,
    pub reviewed_head: Option<String>,
    pub reviewed_wave: i64,
    pub current_wave: i64,
    pub waves_since_rotation: i64,
    pub sweep_started: bool,
    pub threads: serde_json::Value,
    pub run: Option<serde_json::Value>,
    pub pr: Option<serde_json::Value>,
    pub verdict: Option<serde_json::Value>,
    pub attempts: i64,
    pub question: Option<serde_json::Value>,
    pub work_continuation: Option<serde_json::Value>,
    pub version: i64,
}

fn json_optional(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<Option<serde_json::Value>> {
    row.get::<_, Option<String>>(index)?
        .map(|text| serde_json::from_str(&text).map_err(|error| crate::decode_error(index, error)))
        .transpose()
}

impl Store {
    /// Read the durable shards for a batch.
    ///
    /// # Errors
    /// Returns an error if the query or stored JSON is invalid.
    pub fn batch_shards(&self, task: &str) -> Result<Vec<Shard>, StoreError> {
        let mut query = self.connection.prepare("SELECT shard_index,phase,worktree_path,branch,base_head,head,reviewed_head,reviewed_wave,current_wave,waves_since_rotation,sweep_started,threads,run,pr,verdict,attempts,question,work_continuation,version FROM batch_shards WHERE task_id=?1 ORDER BY shard_index")?;
        let rows = query.query_map([task], |row| {
            Ok(Shard {
                index: row.get(0)?,
                phase: row.get(1)?,
                worktree_path: row.get(2)?,
                branch: row.get(3)?,
                base_head: row.get(4)?,
                head: row.get(5)?,
                reviewed_head: row.get(6)?,
                reviewed_wave: row.get(7)?,
                current_wave: row.get(8)?,
                waves_since_rotation: row.get(9)?,
                sweep_started: row.get(10)?,
                threads: json_optional(row, 11)?.ok_or(rusqlite::Error::InvalidQuery)?,
                run: json_optional(row, 12)?,
                pr: json_optional(row, 13)?,
                verdict: json_optional(row, 14)?,
                attempts: row.get(15)?,
                question: json_optional(row, 16)?,
                work_continuation: json_optional(row, 17)?,
                version: row.get(18)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Update a shard only if its version still matches.
    ///
    /// # Errors
    /// Returns an error on a stale version or database failure.
    #[cfg(any(test, feature = "test-util"))]
    pub fn update_batch_shard(&mut self, task: &str, shard: &Shard) -> Result<(), StoreError> {
        let json = |value: &Option<serde_json::Value>| {
            value.as_ref().map(serde_json::to_string).transpose()
        };
        crate::one_row(self.connection.execute("UPDATE batch_shards SET phase=?3,worktree_path=?4,branch=?5,base_head=?6,head=?7,reviewed_head=?8,reviewed_wave=?9,current_wave=?10,waves_since_rotation=?11,sweep_started=?12,threads=?13,run=?14,pr=?15,verdict=?16,attempts=?17,question=?18,work_continuation=?19,version=version+1 WHERE task_id=?1 AND shard_index=?2 AND version=?20", params![task,shard.index,shard.phase,shard.worktree_path,shard.branch,shard.base_head,shard.head,shard.reviewed_head,shard.reviewed_wave,shard.current_wave,shard.waves_since_rotation,shard.sweep_started,serde_json::to_string(&shard.threads)?,json(&shard.run)?,json(&shard.pr)?,json(&shard.verdict)?,shard.attempts,json(&shard.question)?,json(&shard.work_continuation)?,shard.version])?)
    }
}

/// Item counts shared by batch and shard projections.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemCounts {
    pub pending: i64,
    pub leased: i64,
    pub done: i64,
    pub approved: i64,
    pub failed: i64,
    pub skipped: i64,
}

impl Store {
    /// Count items by durable state for a batch or one shard.
    ///
    /// # Errors
    /// Returns an error if the query fails or an unknown item state is stored.
    pub fn batch_item_counts(
        &self,
        task: &str,
        shard: Option<i64>,
    ) -> Result<ItemCounts, StoreError> {
        let mut query = self.connection.prepare(
            "SELECT state, count(*) FROM batch_items WHERE task_id=?1 AND (?2 IS NULL OR shard_index=?2) GROUP BY state",
        )?;
        let rows = query.query_map(params![task, shard], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut counts = ItemCounts::default();
        for row in rows {
            let (state, count) = row?;
            match state.as_str() {
                "pending" => counts.pending = count,
                "leased" => counts.leased = count,
                "done" => counts.done = count,
                "approved" => counts.approved = count,
                "failed" => counts.failed = count,
                "skipped" => counts.skipped = count,
                _ => {
                    return Err(StoreError::PlanningInput(
                        crate::planning::INVALID_PLANNING_INPUT,
                    ));
                }
            }
        }
        Ok(counts)
    }
}

/// The immutable admission configuration and manifest fingerprint.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub shard_count: i64,
    pub wave_size: i64,
    pub rotate_every_waves: Option<i64>,
    pub review_mode: String,
    pub exception_sweep: serde_json::Value,
    pub manifest_digest: Vec<u8>,
    pub total_items: i64,
}

impl Store {
    /// Read the configuration for a batch.
    ///
    /// # Errors
    /// Returns an error if the query or stored JSON is invalid.
    pub fn batch_config(&self, task: &str) -> Result<Option<Config>, StoreError> {
        use rusqlite::OptionalExtension;
        Ok(self.connection.query_row("SELECT shard_count,wave_size,rotate_every_waves,review_mode,exception_sweep,manifest_digest,total_items FROM batch_configs WHERE task_id=?1", [task], |row| Ok(Config {
            shard_count: row.get(0)?, wave_size: row.get(1)?, rotate_every_waves: row.get(2)?, review_mode: row.get(3)?, exception_sweep: json_optional(row,4)?.ok_or(rusqlite::Error::InvalidQuery)?, manifest_digest: row.get(5)?, total_items: row.get(6)?,
        })).optional()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EventDraft, TaskAdmissionFacts};
    use nucleus_core::{Entry, Identity, Task};
    use serde_json::json;

    #[test]
    fn admission_round_trips_without_expanding_the_brief() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        let mut store = crate::settings::test_store(&root.join("engine"));
        let brief = "---\nqueue:\n  complexity: low\n  batch: {shards: 4}\n---\nWork";
        let task = Task::new(
            Identity {
                id: "batch-test".into(),
                reference: "batch-test".into(),
                repository: "fixture/repo".into(),
                base: "main".into(),
                entry: Entry::Brief,
                origin_thread: None,
            },
            brief.into(),
            None,
        );
        let manifest: Manifest = serde_json::from_value(json!({"version":1,"items":(0..1001).map(|n| json!({"id":format!("item-{n}"),"shardKey":format!("group-{}",n%3),"payload":{"value":n}})).collect::<Vec<_>>() })).unwrap();
        let policy = BatchPolicy {
            shards: 4,
            ..BatchPolicy::default()
        };
        let assignment = manifest.partition(policy.shards).unwrap();
        let batch = Admission {
            policy,
            manifest,
            assignment,
        };
        store
            .create_with_facts(
                &task,
                &EventDraft {
                    at: 1,
                    kind: "admitted".into(),
                    detail: String::new(),
                },
                TaskAdmissionFacts {
                    batch: Some(&batch),
                    ..TaskAdmissionFacts::default()
                },
            )
            .unwrap();
        assert_eq!(
            store.row("batch-test").unwrap().unwrap().task.brief().text,
            brief
        );
        assert_eq!(
            store
                .batch_config("batch-test")
                .unwrap()
                .unwrap()
                .total_items,
            1001
        );
        let shards = store.batch_shards("batch-test").unwrap();
        assert_eq!(shards.len(), 3);
        assert_eq!(
            shards
                .iter()
                .map(|s| store.batch_items("batch-test", s.index).unwrap().len())
                .sum::<usize>(),
            1001
        );
        let mut shard = shards[0].clone();
        shard.head = Some("abc".into());
        store.update_batch_shard("batch-test", &shard).unwrap();
        assert!(store.update_batch_shard("batch-test", &shard).is_err());
        let mut item = store
            .batch_items("batch-test", shard.index)
            .unwrap()
            .remove(0);
        item.state = "done".into();
        item.commit_sha = Some("abc".into());
        store.update_batch_item("batch-test", &item).unwrap();
        assert_eq!(
            store.batch_items("batch-test", shard.index).unwrap()[0],
            item
        );
    }
}

mod execution;
pub use execution::{Execution, ItemResult, ShardException, WaveChange, WavePage};
pub(crate) use execution::{
    charging, execution, propagate_controls, save_execution, start_executions,
};
