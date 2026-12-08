//! Durable record of automatic reruns for pre-start cancelled required checks.

use nucleus_core::{Head, WorkflowRunRef};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::{EventDraft, Store, StoreError, append, merge_attempt::canonical_pull_url};

const EVENT: &str = "check_rerun";
/// Maximum automatic reruns of pre-start cancelled required checks per PR head.
pub const MAX_PRE_START_RERUNS: u8 = 3;
/// Cooldown before retrying the same workflow run attempt when GitHub has not
/// yet transitioned the check rollup to pending.
pub const RERUN_SPACING_MS: u64 = 60_000;

/// The PR and exact head a check-rerun record belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckRerunBinding {
    pub pull_url: String,
    pub head: Head,
}

/// Durable counter of pre-start check reruns for one `(task, pull_url, head)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckRerunRecord {
    #[serde(flatten)]
    pub binding: CheckRerunBinding,
    /// Number of rerun attempts claimed for this PR head.
    pub attempts: u8,
    /// Workflow runs targeted by the most recent claimed rerun.
    pub workflow_runs: Vec<WorkflowRunRef>,
    /// Required check names that triggered the most recent claimed rerun.
    pub checks: Vec<String>,
    /// Timestamp (ms) of the most recent claimed rerun.
    pub last_attempt_ms: u64,
}

/// Why a pre-start check rerun is not sent on this pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckRerunBlock {
    /// A rerun for the same workflow run attempts was requested recently; wait
    /// for GitHub to reflect it before retrying or declaring exhaustion.
    Waiting,
    /// The bounded rerun allowance for this PR head has been exhausted.
    Exhausted,
}

/// Result of attempting to claim a pre-start check rerun slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckRerunClaim {
    Claimed(CheckRerunRecord),
    Blocked(CheckRerunBlock),
}

impl CheckRerunRecord {
    /// Whether another rerun may be sent now for `workflow_runs` at `now_ms`.
    #[must_use]
    pub fn block(&self, workflow_runs: &[WorkflowRunRef], now_ms: u64) -> Option<CheckRerunBlock> {
        if self.attempts == 0 {
            return None;
        }
        if !self.workflow_runs.is_empty()
            && self.workflow_runs.as_slice() == workflow_runs
            && now_ms.saturating_sub(self.last_attempt_ms) < RERUN_SPACING_MS
        {
            return Some(CheckRerunBlock::Waiting);
        }
        if self.attempts >= MAX_PRE_START_RERUNS {
            return Some(CheckRerunBlock::Exhausted);
        }
        None
    }
}

impl Store {
    /// Read the current pre-start check rerun record for `(task, pull_url, head)`.
    ///
    /// # Errors
    /// Returns an error if the task journal is unreadable.
    pub fn check_reruns(
        &self,
        task: &str,
        pull_url: &str,
        head: &Head,
    ) -> Result<Option<CheckRerunRecord>, StoreError> {
        read(&self.connection, task, pull_url, head)
    }

    /// Record a rerun attempt before the POST leaves, so restarts and unknown
    /// delivery stay bounded by [`MAX_PRE_START_RERUNS`].
    ///
    /// # Errors
    /// Returns an error if the claim cannot be committed.
    pub fn claim_check_rerun(
        &mut self,
        task: &str,
        binding: CheckRerunBinding,
        checks: Vec<String>,
        workflow_runs: Vec<WorkflowRunRef>,
        now_ms: u64,
    ) -> Result<CheckRerunClaim, StoreError> {
        let tx = self.write_transaction()?;
        let prior = read(&tx, task, &binding.pull_url, &binding.head)?;
        if let Some(block) = prior
            .as_ref()
            .and_then(|prior| prior.block(&workflow_runs, now_ms))
        {
            return Ok(CheckRerunClaim::Blocked(block));
        }
        let claimed = CheckRerunRecord {
            binding,
            attempts: prior.map_or(1, |prior| prior.attempts.saturating_add(1)),
            workflow_runs,
            checks,
            last_attempt_ms: now_ms,
        };
        append(&tx, task, &audit(&claimed, now_ms)?)?;
        tx.commit()?;
        Ok(CheckRerunClaim::Claimed(claimed))
    }

    /// Undo a claimed attempt when GitHub deferred the request before acting.
    ///
    /// # Errors
    /// Returns an error if the rollback cannot be committed.
    pub fn defer_check_rerun(
        &mut self,
        task: &str,
        claimed: &CheckRerunRecord,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let tx = self.write_transaction()?;
        if read(&tx, task, &claimed.binding.pull_url, &claimed.binding.head)?.as_ref()
            != Some(claimed)
        {
            return Ok(());
        }
        let reverted = CheckRerunRecord {
            binding: claimed.binding.clone(),
            attempts: claimed.attempts.saturating_sub(1),
            workflow_runs: Vec::new(),
            checks: claimed.checks.clone(),
            last_attempt_ms: 0,
        };
        append(&tx, task, &audit(&reverted, now_ms)?)?;
        tx.commit()?;
        Ok(())
    }
}

fn read(
    connection: &Connection,
    task: &str,
    pull_url: &str,
    head: &Head,
) -> Result<Option<CheckRerunRecord>, StoreError> {
    let target = (canonical_pull_url(pull_url), head.clone());
    let mut query = connection.prepare_cached(
        "SELECT detail FROM events WHERE task_id = ?1 AND kind = ?2 ORDER BY sequence ASC",
    )?;
    let mut rows = query.query(params![task, EVENT])?;
    let mut effective: Option<CheckRerunRecord> = None;
    while let Some(row) = rows.next()? {
        let detail: String = row.get(0)?;
        let record: CheckRerunRecord = serde_json::from_str(&detail)?;
        let key = (
            canonical_pull_url(&record.binding.pull_url),
            record.binding.head.clone(),
        );
        if key == target {
            effective = Some(record);
        }
    }
    Ok(effective)
}

fn audit(record: &CheckRerunRecord, now_ms: u64) -> Result<EventDraft, StoreError> {
    Ok(EventDraft {
        at: i64::try_from(now_ms).unwrap_or(i64::MAX),
        kind: EVENT.into(),
        detail: serde_json::to_string(record)?,
    })
}
