//! The durable record of merge writes and positive merge receipts (Spec 070 ruling 77).

use nucleus_core::Head;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{EventDraft, Store, StoreError, append};

const EVENT: &str = "merge_attempt";
/// The audit kind of an operator's answer which allows the merge to be sent again.
pub const MERGE_RETRY_AUTHORIZED: &str = "merge_retry_authorized";
const UNANSWERED_LIMIT: u8 = 3;
const SPACING_MS: u64 = 60_000;

/// The exact write the merge record belongs to. The task is the event's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeBinding {
    pub pull_url: String,
    pub head: Head,
    /// The base branch tip read immediately before the write.
    pub base: Head,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeAttempts {
    #[serde(flatten)]
    pub binding: MergeBinding,
    /// Writes claimed without a definite answer from GitHub.
    pub unanswered: u8,
    pub last_attempt_ms: u64,
    /// The merge commit SHA from a positive merge receipt for this binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Head>,
}

/// GitHub's definite answer to a claimed merge write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeAnswer {
    /// GitHub refused the merge (4xx or head mismatch).
    Refused,
    /// GitHub deferred the write without acting on it.
    Deferred,
    /// GitHub answered with a positive merge receipt and its merge commit.
    Merged { commit: Head },
}

/// Why a merge cannot be sent now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeBlock {
    NotDue,
    BaseMoved,
    Exhausted,
    /// A positive merge receipt was recorded, but readback still shows the PR open.
    ReceiptContradicted {
        commit: Head,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeClaim {
    Claimed(MergeAttempts),
    Blocked(MergeBlock),
}

impl MergeAttempts {
    /// What stops another write of `head`. The base is unknown until the
    /// forge preflight reads it. A new head or PR starts afresh.
    #[must_use]
    pub fn block(
        &self,
        pull_url: &str,
        head: &Head,
        base: Option<&Head>,
        now_ms: u64,
    ) -> Option<MergeBlock> {
        if !self.holds(pull_url, head) {
            None
        } else if now_ms.saturating_sub(self.last_attempt_ms) < SPACING_MS {
            Some(MergeBlock::NotDue)
        } else if let Some(commit) = &self.receipt {
            Some(MergeBlock::ReceiptContradicted {
                commit: commit.clone(),
            })
        } else if base.is_some_and(|base| *base != self.binding.base) {
            Some(MergeBlock::BaseMoved)
        } else {
            (self.unanswered >= UNANSWERED_LIMIT).then_some(MergeBlock::Exhausted)
        }
    }

    fn holds(&self, pull_url: &str, head: &Head) -> bool {
        (self.unanswered > 0 || self.receipt.is_some())
            && self.binding.pull_url == pull_url
            && self.binding.head == *head
    }
}

impl Store {
    /// Read the task's merge attempts, unless the operator has since allowed a
    /// fresh send.
    ///
    /// # Errors
    /// Returns an error if the journal is unreadable.
    pub fn merge_attempts(&self, task: &str) -> Result<Option<MergeAttempts>, StoreError> {
        read(&self.connection, task)
    }

    /// Record a write before it leaves, so a lost response survives a restart.
    ///
    /// # Errors
    /// Returns an error if the claim cannot be committed.
    pub fn claim_merge_attempt(
        &mut self,
        task: &str,
        binding: MergeBinding,
        now_ms: u64,
    ) -> Result<MergeClaim, StoreError> {
        let tx = self.write_transaction()?;
        let prior = read(&tx, task)?;
        if let Some(block) = prior.as_ref().and_then(|prior| {
            prior.block(
                &binding.pull_url,
                &binding.head,
                Some(&binding.base),
                now_ms,
            )
        }) {
            return Ok(MergeClaim::Blocked(block));
        }
        let unanswered = prior
            .filter(|prior| prior.holds(&binding.pull_url, &binding.head))
            .map_or(1, |prior| prior.unanswered.saturating_add(1));
        let claimed = MergeAttempts {
            binding,
            unanswered,
            last_attempt_ms: now_ms,
            receipt: None,
        };
        append(&tx, task, &audit(&claimed, now_ms)?)?;
        tx.commit()?;
        Ok(MergeClaim::Claimed(claimed))
    }

    /// Record GitHub's definite answer to a claimed write. A refusal ends the
    /// run of unanswered writes. A deferred write only stops counting. A
    /// positive receipt stores the merge commit and blocks further writes.
    ///
    /// # Errors
    /// Returns an error on a failed commit or a receipt for a stale claim.
    pub fn answer_merge_attempt(
        &mut self,
        task: &str,
        claimed: &MergeAttempts,
        answer: MergeAnswer,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let tx = self.write_transaction()?;
        if read(&tx, task)?.as_ref() != Some(claimed) {
            return if matches!(answer, MergeAnswer::Merged { .. }) {
                Err(StoreError::StaleTask)
            } else {
                Ok(())
            };
        }
        let mut answered = claimed.clone();
        match answer {
            MergeAnswer::Refused => answered.unanswered = 0,
            MergeAnswer::Deferred => answered.unanswered = claimed.unanswered.saturating_sub(1),
            MergeAnswer::Merged { commit } => {
                answered.unanswered = 0;
                answered.receipt = Some(commit);
            }
        }
        append(&tx, task, &audit(&answered, now_ms)?)?;
        tx.commit()?;
        Ok(())
    }
}

fn read(connection: &Connection, task: &str) -> Result<Option<MergeAttempts>, StoreError> {
    let latest: Option<(String, String)> = connection
        .query_row(
            "SELECT kind, detail FROM events WHERE task_id = ?1 AND kind IN (?2, ?3)
             ORDER BY sequence DESC LIMIT 1",
            params![task, EVENT, MERGE_RETRY_AUTHORIZED],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    latest
        .filter(|(kind, _)| kind == EVENT)
        .map(|(_, detail)| Ok(serde_json::from_str(&detail)?))
        .transpose()
}

fn audit(attempts: &MergeAttempts, now_ms: u64) -> Result<EventDraft, StoreError> {
    Ok(EventDraft {
        at: i64::try_from(now_ms).unwrap_or(i64::MAX),
        kind: EVENT.into(),
        detail: serde_json::to_string(attempts)?,
    })
}
