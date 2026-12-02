//! The durable record of merge writes and positive merge receipts (Spec 070 ruling 77).

use nucleus_core::Head;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{EventDraft, Store, StoreError, append};

const EVENT: &str = "merge_attempt";
/// The audit kind of an operator's answer which allows the merge to be sent again.
pub const MERGE_RETRY_AUTHORIZED: &str = "merge_retry_authorized";
const UNANSWERED_LIMIT: u8 = 3;
const SPACING_MS: u64 = 60_000;

/// Which operator merge question a retry authorization answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeRetryQuestion {
    MergeUnanswered,
    MergeReceiptContradicted,
}

impl MergeRetryQuestion {
    const fn matches(self, attempt: &MergeAttempts) -> bool {
        match self {
            Self::MergeUnanswered => attempt.receipt.is_none(),
            Self::MergeReceiptContradicted => attempt.receipt.is_some(),
        }
    }
}

/// The retry clearance payload written on [`MERGE_RETRY_AUTHORIZED`] events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeRetryClearance {
    pub pull_url: String,
    pub head: Head,
    pub question: MergeRetryQuestion,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredRetryClearance {
    pull_url: Option<String>,
    head: Option<Head>,
    question: Option<MergeRetryQuestion>,
}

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
    #[serde(skip, default = "unrecorded_receipt_time")]
    receipt_at_ms: i64,
}

const fn unrecorded_receipt_time() -> i64 {
    -1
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
        let started_at = u64::try_from(self.receipt_at_ms).unwrap_or(self.last_attempt_ms);
        if !self.holds(pull_url, head) {
            None
        } else if now_ms.saturating_sub(started_at) < SPACING_MS {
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

    /// Whether this record must hand off to the operator instead of waiting for
    /// another merge write.
    #[must_use]
    pub const fn needs_handoff(&self) -> bool {
        self.receipt.is_some() || self.unanswered >= UNANSWERED_LIMIT
    }

    fn holds(&self, pull_url: &str, head: &Head) -> bool {
        (self.unanswered > 0 || self.receipt.is_some())
            && self.binding.head == *head
            && canonical_pull_url(&self.binding.pull_url) == canonical_pull_url(pull_url)
    }
}

impl Store {
    /// Read the task's effective merge attempts for one canonical PR and head,
    /// unless the operator has since authorized a matching retry.
    ///
    /// # Errors
    /// Returns an error if the journal is unreadable.
    pub fn merge_attempts(
        &self,
        task: &str,
        pull_url: &str,
        head: &Head,
    ) -> Result<Option<MergeAttempts>, StoreError> {
        read(&self.connection, task, pull_url, head)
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
        let prior = read(&tx, task, &binding.pull_url, &binding.head)?;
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
        let claimed = MergeAttempts {
            binding,
            unanswered: prior.map_or(1, |prior| prior.unanswered.saturating_add(1)),
            last_attempt_ms: now_ms,
            receipt: None,
            receipt_at_ms: unrecorded_receipt_time(),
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
        if read(&tx, task, &claimed.binding.pull_url, &claimed.binding.head)?.as_ref()
            != Some(claimed)
        {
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

fn read(
    connection: &Connection,
    task: &str,
    pull_url: &str,
    head: &Head,
) -> Result<Option<MergeAttempts>, StoreError> {
    let target = (canonical_pull_url(pull_url), head.clone());
    let mut query = connection.prepare_cached(
        "SELECT kind, detail, at FROM events WHERE task_id = ?1 AND kind IN (?2, ?3)
         ORDER BY sequence ASC",
    )?;
    let mut rows = query.query(params![task, EVENT, MERGE_RETRY_AUTHORIZED])?;
    let mut effective: Option<MergeAttempts> = None;
    let mut last_key: Option<(String, Head)> = None;
    while let Some(row) = rows.next()? {
        let (kind, detail): (String, String) = (row.get(0)?, row.get(1)?);
        if kind == EVENT {
            let mut attempt: MergeAttempts = serde_json::from_str(&detail)?;
            let key = (
                canonical_pull_url(&attempt.binding.pull_url),
                attempt.binding.head.clone(),
            );
            if key == target {
                if attempt.receipt.is_some() {
                    attempt.receipt_at_ms = row.get(2)?;
                }
                effective = Some(attempt);
            }
            last_key = Some(key);
        } else if detail.trim().is_empty() {
            if last_key.as_ref() == Some(&target) {
                effective = None;
            }
            last_key = None;
        } else if let Ok(clearance) = serde_json::from_str::<StoredRetryClearance>(&detail) {
            match (clearance.pull_url, clearance.head, clearance.question) {
                (Some(url), Some(cleared_head), Some(question)) => {
                    let key = (canonical_pull_url(&url), cleared_head);
                    if key == target && effective.as_ref().is_some_and(|a| question.matches(a)) {
                        effective = None;
                    }
                    if last_key.as_ref() == Some(&key) {
                        last_key = None;
                    }
                }
                (None, Some(cleared_head), None)
                    if last_key.as_ref().is_some_and(|(_, h)| *h == cleared_head) =>
                {
                    if last_key.as_ref() == Some(&target) {
                        effective = None;
                    }
                    last_key = None;
                }
                _ => {}
            }
        }
    }
    Ok(effective)
}

fn canonical_pull_url(value: &str) -> String {
    let trimmed = value.trim();
    let Ok(url) = Url::parse(trimmed) else {
        return trimmed.to_owned();
    };
    if url.scheme() != "https"
        || url.host_str() != Some("github.com")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return trimmed.to_owned();
    }
    let Some(segments) = url.path_segments() else {
        return trimmed.to_owned();
    };
    let mut parts: Vec<&str> = segments.collect();
    if parts.last() == Some(&"") {
        parts.pop();
    }
    let [owner, repo, "pull", number] = parts.as_slice() else {
        return trimmed.to_owned();
    };
    let Ok(number) = number.parse::<i32>() else {
        return trimmed.to_owned();
    };
    if number <= 0 {
        return trimmed.to_owned();
    }
    format!(
        "https://github.com/{}/{}/pull/{number}",
        owner.to_ascii_lowercase(),
        repo.to_ascii_lowercase()
    )
}

fn audit(attempts: &MergeAttempts, now_ms: u64) -> Result<EventDraft, StoreError> {
    Ok(EventDraft {
        at: i64::try_from(now_ms).unwrap_or(i64::MAX),
        kind: EVENT.into(),
        detail: serde_json::to_string(attempts)?,
    })
}
