//! Durable record of automatic reruns for pre-start cancelled required checks.

use std::collections::BTreeSet;

use nucleus_core::{
    Head, RunnerShortage, ShortageFailure, ShortageLink, ShortageProof, StarvedJob, WorkflowRunRef,
};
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
    /// Runs of the most recent rerun that GitHub refused or was never sent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    settled: Vec<WorkflowRunRef>,
    /// Runs of earlier reruns that never got a known outcome. Later replies
    /// say nothing about those.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    earlier_unsettled: Vec<WorkflowRunRef>,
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
        if self
            .workflow_runs
            .iter()
            .any(|sent| workflow_runs.contains(sent))
            && now_ms.saturating_sub(self.last_attempt_ms) < RERUN_SPACING_MS
        {
            return Some(CheckRerunBlock::Waiting);
        }
        if self.attempts >= MAX_PRE_START_RERUNS {
            return Some(CheckRerunBlock::Exhausted);
        }
        None
    }

    /// Whether a rerun was sent for this run attempt and has no known outcome.
    /// A refusal settles only the request it answers. A later attempt settles all.
    #[must_use]
    pub fn is_unsettled(&self, run: WorkflowRunRef) -> bool {
        self.unsettled().contains(&run)
    }

    /// Every run attempt with a rerun that has no known outcome.
    #[must_use]
    pub fn unsettled(&self) -> BTreeSet<WorkflowRunRef> {
        self.workflow_runs
            .iter()
            .filter(|run| !self.settled.contains(run))
            .chain(&self.earlier_unsettled)
            .copied()
            .collect()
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
            attempts: prior
                .as_ref()
                .map_or(1, |prior| prior.attempts.saturating_add(1)),
            workflow_runs,
            checks,
            last_attempt_ms: now_ms,
            settled: Vec::new(),
            earlier_unsettled: prior
                .map(|prior| prior.unsettled().into_iter().collect())
                .unwrap_or_default(),
        };
        append(&tx, task, &audit(&claimed, now_ms)?)?;
        tx.commit()?;
        Ok(CheckRerunClaim::Claimed(claimed))
    }

    /// Record the runs of a claimed rerun that GitHub refused or was never sent.
    ///
    /// # Errors
    /// Returns an error if the outcome cannot be committed.
    pub fn settle_check_rerun(
        &mut self,
        task: &str,
        claimed: &CheckRerunRecord,
        settled: Vec<WorkflowRunRef>,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let tx = self.write_transaction()?;
        if read(&tx, task, &claimed.binding.pull_url, &claimed.binding.head)?.as_ref()
            == Some(claimed)
        {
            let answered = CheckRerunRecord {
                settled,
                ..claimed.clone()
            };
            append(&tx, task, &audit(&answered, now_ms)?)?;
        }
        tx.commit()?;
        Ok(())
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
            settled: Vec::new(),
            earlier_unsettled: claimed.earlier_unsettled.clone(),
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

const RUNNER_EVENT: &str = "runner_rerun";
const FIRST_RUNNER_DELAY_MS: u64 = 120_000;
const MAX_RUNNER_DELAY_MS: u64 = 3_600_000;
const RUNNER_BUDGET_MS: u64 = 86_400_000;
/// How long to retry reading evidence before going on without it.
const EVIDENCE_READ_MS: u64 = 300_000;

/// Retry budget and write intents for runner shortages on one PR head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnerReruns {
    #[serde(flatten)]
    pub binding: CheckRerunBinding,
    pub first_cancelled_ms: u64,
    pub last_cancelled_ms: u64,
    /// GitHub has confirmed a runner shortage on this head. Until then nothing
    /// is rerun for one.
    #[serde(default = "confirmed")]
    pub confirmed: bool,
    pub attempts: u32,
    last_attempt_ms: u64,
    /// Keep all claimed GitHub attempts in case a later observation replays one.
    claimed_runs: Vec<WorkflowRunRef>,
    /// Failed checks last seen beside the shortage, and what ties them to it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<ShortageFailure>,
    /// The one rerun this head may spend on a failure without proof.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unproven_rerun: Option<WorkflowRunRef>,
    /// Failures for the worker: unproven ones seen after that rerun, and those
    /// whose cancelled job was never confirmed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worker_checks: Vec<String>,
    /// Run attempts with evidence that couldn't be read, and since when.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unread: Vec<UnreadEvidence>,
    /// Every job confirmed to have had no runner on this head.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    starved_jobs: Vec<StarvedJob>,
    /// The latest proven link of each failed check in each workflow run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    proven: Vec<ShortageFailure>,
}

/// Records from before the field existed were made only for confirmed shortages.
const fn confirmed() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnreadEvidence {
    run: WorkflowRunRef,
    since_ms: u64,
}

impl RunnerReruns {
    fn is_unproven(&self, failure: &ShortageFailure, now_ms: u64) -> bool {
        match failure.link {
            ShortageLink::Needs(_) | ShortageLink::Unconfirmed(_) => false,
            ShortageLink::Unproven(_) => true,
            ShortageLink::Unread(_) => self.stayed_unread(failure.run, now_ms),
        }
    }

    fn stayed_unread(&self, run: WorkflowRunRef, now_ms: u64) -> bool {
        self.unread.iter().any(|unread| {
            unread.run == run && now_ms >= unread.since_ms.saturating_add(EVIDENCE_READ_MS)
        })
    }

    fn is_for_worker(&self, failure: &ShortageFailure, now_ms: u64) -> bool {
        if matches!(failure.link, ShortageLink::Unconfirmed(_)) {
            // A rerun already sent for this attempt may still replace the failure.
            return self.can_target(failure.run) && self.stayed_unread(failure.run, now_ms);
        }
        // The attempt that was rerun can be read again before GitHub moves on.
        self.unproven_rerun.is_some_and(|spent| {
            self.is_unproven(failure, now_ms)
                && (failure.run.run_id != spent.run_id
                    || failure.run.run_attempt > spent.run_attempt)
        })
    }

    /// The evidence a later read error can't undo.
    #[must_use]
    pub fn proof(&self) -> ShortageProof {
        ShortageProof {
            head: self.binding.head.clone(),
            jobs: self.starved_jobs.clone(),
            needs: self.proven.clone(),
        }
    }

    fn keep_proof(&mut self, shortage: &RunnerShortage) {
        for job in &shortage.jobs {
            if !self.starved_jobs.contains(job) {
                self.starved_jobs.push(*job);
            }
        }
        for failure in &shortage.failures {
            if !matches!(failure.link, ShortageLink::Needs(_)) {
                continue;
            }
            let earlier = self.proven.iter_mut().find(|earlier| {
                earlier.check == failure.check && earlier.run.run_id == failure.run.run_id
            });
            match earlier {
                Some(earlier) => earlier.clone_from(failure),
                None => self.proven.push(failure.clone()),
            }
        }
    }

    fn observe_cancellations(&mut self, shortage: &RunnerShortage) {
        if shortage.confirmed && !self.confirmed {
            self.confirmed = true;
            self.first_cancelled_ms = shortage.first_cancelled_ms;
            self.last_cancelled_ms = shortage.last_cancelled_ms;
        } else if shortage.confirmed == self.confirmed {
            self.first_cancelled_ms = self.first_cancelled_ms.min(shortage.first_cancelled_ms);
            self.last_cancelled_ms = self.last_cancelled_ms.max(shortage.last_cancelled_ms);
        }
    }

    fn observe_failures(&mut self, failures: &[ShortageFailure], now_ms: u64) {
        let runs = failures
            .iter()
            .filter(|failure| {
                matches!(
                    failure.link,
                    ShortageLink::Unread(_) | ShortageLink::Unconfirmed(_)
                )
            })
            .map(|failure| failure.run)
            .collect::<BTreeSet<_>>();
        self.unread = runs
            .into_iter()
            .map(|run| {
                let earlier = self.unread.iter().find(|unread| unread.run == run).copied();
                earlier.unwrap_or(UnreadEvidence {
                    run,
                    since_ms: now_ms,
                })
            })
            .collect();
        self.failures = failures.to_vec();
        self.worker_checks = failures
            .iter()
            .filter(|failure| self.is_for_worker(failure, now_ms))
            .map(|failure| failure.check.clone())
            .collect();
    }

    #[must_use]
    pub const fn expires_ms(&self) -> u64 {
        self.first_cancelled_ms.saturating_add(RUNNER_BUDGET_MS)
    }

    #[must_use]
    pub fn next_retry_ms(&self) -> u64 {
        let delay = (FIRST_RUNNER_DELAY_MS << self.attempts.min(5)).min(MAX_RUNNER_DELAY_MS);
        self.last_cancelled_ms
            .max(self.last_attempt_ms)
            .saturating_add(delay)
            .max(
                self.unread
                    .iter()
                    .map(|unread| unread.since_ms.saturating_add(EVIDENCE_READ_MS))
                    .max()
                    .unwrap_or_default(),
            )
    }

    /// Run attempts that were sent a rerun GitHub didn't refuse.
    #[must_use]
    pub fn sent(&self) -> &[WorkflowRunRef] {
        &self.claimed_runs
    }

    #[must_use]
    pub fn can_target(&self, run: WorkflowRunRef) -> bool {
        !self
            .claimed_runs
            .iter()
            .any(|claimed| claimed.run_id == run.run_id && claimed.run_attempt >= run.run_attempt)
    }
}

impl Store {
    /// Read retry evidence for one exact head.
    ///
    /// # Errors
    /// Returns a storage error if the task journal cannot be read.
    pub fn runner_reruns(
        &self,
        task: &str,
        binding: &CheckRerunBinding,
    ) -> Result<Option<RunnerReruns>, StoreError> {
        read_runner_reruns(&self.connection, task, binding)
    }

    /// Start or refresh the head's budget from GitHub's cancellation timestamps.
    ///
    /// # Errors
    /// Returns a storage error if the observation cannot be committed.
    pub fn observe_runner_reruns(
        &mut self,
        task: &str,
        binding: &CheckRerunBinding,
        shortage: &RunnerShortage,
        now_ms: u64,
    ) -> Result<RunnerReruns, StoreError> {
        let tx = self.write_transaction()?;
        let earlier = read_runner_reruns(&tx, task, binding)?;
        let mut record = earlier.clone().unwrap_or_else(|| RunnerReruns {
            binding: binding.clone(),
            first_cancelled_ms: shortage.first_cancelled_ms,
            last_cancelled_ms: shortage.last_cancelled_ms,
            confirmed: shortage.confirmed,
            attempts: 0,
            last_attempt_ms: 0,
            claimed_runs: Vec::new(),
            failures: Vec::new(),
            unproven_rerun: None,
            worker_checks: Vec::new(),
            unread: Vec::new(),
            starved_jobs: Vec::new(),
            proven: Vec::new(),
        });
        record.observe_cancellations(shortage);
        record.keep_proof(shortage);
        record.observe_failures(&shortage.failures, now_ms);
        if earlier.as_ref() != Some(&record) {
            append(&tx, task, &runner_audit(&record, now_ms)?)?;
        }
        tx.commit()?;
        Ok(record)
    }

    /// Journal one eligible write immediately before it leaves for GitHub.
    ///
    /// # Errors
    /// Returns a storage error if the claim cannot be committed.
    pub fn claim_runner_rerun(
        &mut self,
        task: &str,
        binding: &CheckRerunBinding,
        run: WorkflowRunRef,
        now_ms: u64,
    ) -> Result<Option<RunnerReruns>, StoreError> {
        let tx = self.write_transaction()?;
        let Some(mut record) = read_runner_reruns(&tx, task, binding)? else {
            return Ok(None);
        };
        if !record.confirmed
            || now_ms >= record.expires_ms()
            || now_ms < record.next_retry_ms()
            || !record.can_target(run)
            || !record.worker_checks.is_empty()
        {
            return Ok(None);
        }
        record.attempts += 1;
        record.last_attempt_ms = now_ms;
        record.claimed_runs.push(run);
        if record
            .failures
            .iter()
            .any(|failure| failure.run == run && record.is_unproven(failure, now_ms))
        {
            record.unproven_rerun = Some(run);
        }
        append(&tx, task, &runner_audit(&record, now_ms)?)?;
        tx.commit()?;
        Ok(Some(record))
    }

    /// A definitive refusal permits a later attempt after the recorded backoff.
    ///
    /// # Errors
    /// Returns a storage error if the settled refusal cannot be committed.
    pub fn refuse_runner_rerun(
        &mut self,
        task: &str,
        claimed: &RunnerReruns,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let tx = self.write_transaction()?;
        if read_runner_reruns(&tx, task, &claimed.binding)?.as_ref() == Some(claimed) {
            let mut record = claimed.clone();
            let refused = record.claimed_runs.pop();
            if record.unproven_rerun == refused {
                record.unproven_rerun = None;
            }
            append(&tx, task, &runner_audit(&record, now_ms)?)?;
        }
        tx.commit()?;
        Ok(())
    }
}

fn read_runner_reruns(
    connection: &Connection,
    task: &str,
    binding: &CheckRerunBinding,
) -> Result<Option<RunnerReruns>, StoreError> {
    let url = canonical_pull_url(&binding.pull_url);
    let mut query = connection.prepare_cached(
        "SELECT detail FROM events WHERE task_id = ?1 AND kind = ?2 ORDER BY sequence DESC",
    )?;
    let mut rows = query.query(params![task, RUNNER_EVENT])?;
    while let Some(row) = rows.next()? {
        let detail: String = row.get(0)?;
        let record: RunnerReruns = serde_json::from_str(&detail)?;
        if record.binding.head == binding.head
            && canonical_pull_url(&record.binding.pull_url) == url
        {
            return Ok(Some(record));
        }
    }
    Ok(None)
}

fn runner_audit(record: &RunnerReruns, now_ms: u64) -> Result<EventDraft, StoreError> {
    Ok(EventDraft {
        at: i64::try_from(now_ms).unwrap_or(i64::MAX),
        kind: RUNNER_EVENT.into(),
        detail: serde_json::to_string(record)?,
    })
}
