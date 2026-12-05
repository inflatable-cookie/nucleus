//! Milestone barrier reconciliation, QA evaluation, check-in closeout, and durable wakeups.

use nucleus_core::{
    MilestoneQaEvaluation, MilestoneQaVerdict, Phase, ReportArtifact, Task,
    evaluate_milestone_qa_record,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::milestone::{
    MilestoneMemberEndReason, MilestoneOutcome, MilestoneRow, MilestoneStatus, MilestoneTargetKind,
    MilestoneWriteResult, ReceiptInsert, finish_milestone_write, hash_request_digest,
    prepare_revision_write, read_members, read_milestone_row, record_milestone_history,
    validate_request_id,
};
use super::{
    Horizon, Item, ItemKind, ItemRecord, ItemState, Lane, LaneDisposition, LaneRecord,
    MAX_TEXT_BYTES, Plan, PlanRecord, WriteAt, list, read, sequence::read_sequence,
};
use crate::{
    EventDraft, Store, StoreError, TaskAdmissionFacts, TellSubmission, admit, load, numbers,
    tells::insert_tell_in_tx,
};

pub const MILESTONE_WAKEUP_PREFIX: &str = "milestone-wakeup-";

/// Lifecycle state of one milestone barrier attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneBarrierState {
    Running,
    Closed,
    Retired,
}

impl MilestoneBarrierState {
    fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "running" => Ok(Self::Running),
            "closed" => Ok(Self::Closed),
            "retired" => Ok(Self::Retired),
            _ => Err(StoreError::PlanningInput),
        }
    }
}

/// Phase of a milestone barrier attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneBarrierPhase {
    Qa,
    CheckIn,
}

impl MilestoneBarrierPhase {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Qa => "qa",
            Self::CheckIn => "check_in",
        }
    }

    fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "qa" => Ok(Self::Qa),
            "check_in" => Ok(Self::CheckIn),
            _ => Err(StoreError::PlanningInput),
        }
    }
}

/// Why a running barrier attempt was retired when a member lane left `done`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneRetiredCause {
    MemberReopened,
    MemberDropped,
}

impl MilestoneRetiredCause {
    const fn as_str(self) -> &'static str {
        match self {
            Self::MemberReopened => "member_reopened",
            Self::MemberDropped => "member_dropped",
        }
    }

    fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "member_reopened" => Ok(Self::MemberReopened),
            "member_dropped" => Ok(Self::MemberDropped),
            _ => Err(StoreError::PlanningInput),
        }
    }
}

/// Resolution recorded via `milestone.close` after an operator-planner conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneCloseOutcome {
    #[serde(alias = "approve", alias = "approve_release")]
    ReleaseApproved,
    #[serde(alias = "continue")]
    Checked,
    #[serde(alias = "hold")]
    Held,
    #[serde(alias = "redirect")]
    Redirected,
}

impl MilestoneCloseOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReleaseApproved => "release_approved",
            Self::Checked => "checked",
            Self::Held => "held",
            Self::Redirected => "redirected",
        }
    }
}

/// What a non-draft, unsettled milestone is currently waiting on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneWaitingState {
    OpenMembers,
    QaAdmission,
    QaRunning,
    QaReportReady,
    QaFailed,
    OperatorConversation,
}

/// Durable transition kinds for milestone planner wakeups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneWakeupTransition {
    MilestoneBarrierReady,
    MilestoneQaReported,
    MilestoneQaFailed,
    MilestoneCheckinRaised,
    MilestoneRedirected,
    MilestoneAttemptRetired,
    MilestoneSettled,
}

impl MilestoneWakeupTransition {
    const fn as_str(self) -> &'static str {
        match self {
            Self::MilestoneBarrierReady => "milestone_barrier_ready",
            Self::MilestoneQaReported => "milestone_qa_reported",
            Self::MilestoneQaFailed => "milestone_qa_failed",
            Self::MilestoneCheckinRaised => "milestone_checkin_raised",
            Self::MilestoneRedirected => "milestone_redirected",
            Self::MilestoneAttemptRetired => "milestone_attempt_retired",
            Self::MilestoneSettled => "milestone_settled",
        }
    }

    fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "milestone_barrier_ready" => Ok(Self::MilestoneBarrierReady),
            "milestone_qa_reported" => Ok(Self::MilestoneQaReported),
            "milestone_qa_failed" => Ok(Self::MilestoneQaFailed),
            "milestone_checkin_raised" => Ok(Self::MilestoneCheckinRaised),
            "milestone_redirected" => Ok(Self::MilestoneRedirected),
            "milestone_attempt_retired" => Ok(Self::MilestoneAttemptRetired),
            "milestone_settled" => Ok(Self::MilestoneSettled),
            _ => Err(StoreError::PlanningInput),
        }
    }
}

/// Durable record of one milestone barrier attempt and its QA / check-in state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MilestoneBarrier {
    pub attempt: i64,
    pub state: MilestoneBarrierState,
    pub phase: MilestoneBarrierPhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qa_task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qa_task_reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qa_task_phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<MilestoneQaVerdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict_artifact: Option<ReportArtifact>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qa_result: Option<MilestoneQaEvaluation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retired_cause: Option<MilestoneRetiredCause>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<i64>,
}

/// Durable milestone wakeup exposed in `attention_list` and delivered to the project's planner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MilestoneWakeup {
    pub id: String,
    pub project_id: String,
    pub milestone_id: String,
    pub milestone_title: String,
    pub target_kind: MilestoneTargetKind,
    pub attempt: i64,
    pub transition: MilestoneWakeupTransition,
    pub cause_key: String,
    pub payload: Value,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acknowledged_by: Option<String>,
}

/// Input recorded by `milestone.close` after operator–planner conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloseMilestoneInput {
    #[serde(default)]
    pub outcome: Option<MilestoneCloseOutcome>,
    pub reason: String,
    #[serde(default)]
    pub relayed: Option<String>,
}

/// Running `qa` barrier waiting for `origin/main` pin and report-only QA task admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMilestoneQaAdmission {
    pub project_id: String,
    pub milestone_id: String,
    pub attempt: i64,
    pub title: String,
    pub scope: String,
    pub target_kind: MilestoneTargetKind,
    pub report_lane_key: String,
    pub pin_sha: Option<String>,
    pub members: Vec<String>,
}

pub(crate) fn upgrade_milestone_schema_v24(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS milestone_barriers (
          project_id TEXT NOT NULL,
          milestone_id TEXT NOT NULL,
          attempt INTEGER NOT NULL CHECK(attempt > 0),
          state TEXT NOT NULL CHECK(state IN ('running', 'closed', 'retired')),
          phase TEXT NOT NULL CHECK(phase IN ('qa', 'check_in')),
          pin_sha TEXT,
          qa_task_id TEXT,
          verdict TEXT CHECK(verdict IS NULL OR verdict IN ('pass', 'fail', 'incomplete')),
          verdict_artifact TEXT CHECK(verdict_artifact IS NULL OR json_valid(verdict_artifact)),
          qa_result_json TEXT CHECK(qa_result_json IS NULL OR json_valid(qa_result_json)),
          cause TEXT,
          retired_cause TEXT CHECK(retired_cause IS NULL OR retired_cause IN ('member_reopened', 'member_dropped')),
          created_at INTEGER NOT NULL,
          updated_at INTEGER NOT NULL,
          closed_at INTEGER,
          PRIMARY KEY (project_id, milestone_id, attempt),
          FOREIGN KEY (project_id, milestone_id) REFERENCES milestones(project_id, id),
          FOREIGN KEY (qa_task_id) REFERENCES tasks(id)
        ) STRICT;

        CREATE UNIQUE INDEX IF NOT EXISTS milestone_barriers_one_running
          ON milestone_barriers (project_id, milestone_id)
          WHERE state = 'running';

        CREATE UNIQUE INDEX IF NOT EXISTS milestone_barriers_qa_task
          ON milestone_barriers (qa_task_id)
          WHERE qa_task_id IS NOT NULL;

        CREATE TABLE IF NOT EXISTS milestone_wakeups (
          id TEXT PRIMARY KEY,
          project_id TEXT NOT NULL,
          milestone_id TEXT NOT NULL,
          attempt INTEGER NOT NULL CHECK(attempt >= 0),
          transition TEXT NOT NULL CHECK(transition IN (
            'milestone_barrier_ready',
            'milestone_qa_reported',
            'milestone_qa_failed',
            'milestone_checkin_raised',
            'milestone_redirected',
            'milestone_attempt_retired',
            'milestone_settled'
          )),
          cause_key TEXT NOT NULL,
          payload TEXT NOT NULL CHECK(json_valid(payload)),
          created_at INTEGER NOT NULL,
          settled_at INTEGER,
          acknowledged_by TEXT,
          FOREIGN KEY (project_id, milestone_id) REFERENCES milestones(project_id, id)
        ) STRICT;

        CREATE UNIQUE INDEX IF NOT EXISTS milestone_wakeups_cause
          ON milestone_wakeups (project_id, milestone_id, attempt, transition, cause_key);

        CREATE TABLE milestone_write_receipts_v24 (
          project_id TEXT NOT NULL,
          receipt_id TEXT NOT NULL CHECK(length(trim(receipt_id)) > 0),
          request_id TEXT CHECK(request_id IS NULL OR length(trim(request_id)) > 0),
          recovery_key TEXT CHECK(recovery_key IS NULL OR length(trim(recovery_key)) > 0),
          operation TEXT NOT NULL CHECK(operation IN ('create', 'edit', 'lane_add', 'lane_remove', 'activate', 'reopen', 'cancel', 'close')),
          milestone_id TEXT NOT NULL,
          expected_revision INTEGER CHECK(expected_revision IS NULL OR expected_revision > 0),
          resulting_revision INTEGER NOT NULL CHECK(resulting_revision > 0),
          request_digest TEXT NOT NULL,
          actor TEXT NOT NULL,
          recorded_at INTEGER NOT NULL,
          response_json TEXT NOT NULL CHECK(json_valid(response_json)),
          PRIMARY KEY (project_id, receipt_id),
          FOREIGN KEY (project_id, milestone_id) REFERENCES milestones(project_id, id)
        ) STRICT;

        INSERT INTO milestone_write_receipts_v24 (
          project_id, receipt_id, request_id, recovery_key, operation, milestone_id,
          expected_revision, resulting_revision, request_digest, actor, recorded_at, response_json
        )
        SELECT project_id, receipt_id, request_id, recovery_key, operation, milestone_id,
               expected_revision, resulting_revision, request_digest, actor, recorded_at, response_json
        FROM milestone_write_receipts;

        DROP TABLE milestone_write_receipts;
        ALTER TABLE milestone_write_receipts_v24 RENAME TO milestone_write_receipts;

        CREATE UNIQUE INDEX IF NOT EXISTS milestone_write_receipts_request
          ON milestone_write_receipts (project_id, request_id)
          WHERE request_id IS NOT NULL;

        CREATE INDEX IF NOT EXISTS milestone_write_receipts_recovery
          ON milestone_write_receipts (project_id, recovery_key)
          WHERE recovery_key IS NOT NULL;",
    )?;
    Ok(())
}

pub(super) fn waiting_state(
    status: MilestoneStatus,
    current_barrier: Option<&MilestoneBarrier>,
) -> Option<MilestoneWaitingState> {
    match status {
        MilestoneStatus::Open => Some(MilestoneWaitingState::OpenMembers),
        MilestoneStatus::Qa => match current_barrier {
            Some(barrier) if barrier.qa_task_id.is_none() => {
                Some(MilestoneWaitingState::QaAdmission)
            }
            Some(barrier) if barrier.qa_task_phase.as_deref() == Some("report_ready") => {
                Some(MilestoneWaitingState::QaReportReady)
            }
            _ => Some(MilestoneWaitingState::QaRunning),
        },
        MilestoneStatus::QaFailed => Some(MilestoneWaitingState::QaFailed),
        MilestoneStatus::CheckIn => Some(MilestoneWaitingState::OperatorConversation),
        MilestoneStatus::Draft | MilestoneStatus::Settled | MilestoneStatus::Cancelled => None,
    }
}

pub(super) fn read_barriers(
    db: &Connection,
    project: &str,
    milestone_id: &str,
) -> Result<Vec<MilestoneBarrier>, StoreError> {
    let mut query = db.prepare_cached(
        "SELECT b.attempt, b.state, b.phase, b.pin_sha, b.qa_task_id,
                t.repository, t.reference, tn.number, t.phase,
                b.verdict, b.verdict_artifact, b.qa_result_json, b.cause, b.retired_cause,
                b.created_at, b.updated_at, b.closed_at
         FROM milestone_barriers b
         LEFT JOIN tasks t ON t.id = b.qa_task_id
         LEFT JOIN task_numbers tn ON tn.task_id = t.id
         WHERE b.project_id = ?1 AND b.milestone_id = ?2
         ORDER BY b.attempt ASC",
    )?;
    let rows = query.query_map(params![project, milestone_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, Option<i64>>(7)?,
            row.get::<_, Option<String>>(8)?,
            row.get::<_, Option<String>>(9)?,
            row.get::<_, Option<String>>(10)?,
            row.get::<_, Option<String>>(11)?,
            row.get::<_, Option<String>>(12)?,
            row.get::<_, Option<String>>(13)?,
            row.get::<_, i64>(14)?,
            row.get::<_, i64>(15)?,
            row.get::<_, Option<i64>>(16)?,
        ))
    })?;
    let mut barriers = Vec::new();
    for row in rows {
        let (
            attempt,
            state,
            phase,
            pin_sha,
            qa_task_id,
            task_repo,
            task_ref,
            task_number,
            qa_task_phase,
            verdict,
            verdict_artifact,
            qa_result_json,
            cause,
            retired_cause,
            created_at,
            updated_at,
            closed_at,
        ) = row?;
        let qa_task_reference = match (task_repo, task_number, task_ref) {
            (Some(repo), Some(num), _) => Some(numbers::reference(&repo, num)),
            (_, None, Some(raw_ref)) => Some(raw_ref),
            _ => None,
        };
        let verdict = verdict
            .as_deref()
            .map(|raw| match raw {
                "pass" => Ok(MilestoneQaVerdict::Pass),
                "fail" => Ok(MilestoneQaVerdict::Fail),
                "incomplete" => Ok(MilestoneQaVerdict::Incomplete),
                _ => Err(StoreError::PlanningInput),
            })
            .transpose()?;
        let verdict_artifact = verdict_artifact
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        let qa_result = qa_result_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        barriers.push(MilestoneBarrier {
            attempt,
            state: MilestoneBarrierState::parse(&state)?,
            phase: MilestoneBarrierPhase::parse(&phase)?,
            pin_sha,
            qa_task_id,
            qa_task_reference,
            qa_task_phase,
            verdict,
            verdict_artifact,
            qa_result,
            cause,
            retired_cause: retired_cause
                .as_deref()
                .map(MilestoneRetiredCause::parse)
                .transpose()?,
            created_at,
            updated_at,
            closed_at,
        });
    }
    Ok(barriers)
}

pub(super) fn read_pending_wakeups(
    db: &Connection,
    project: &str,
    milestone_id: &str,
) -> Result<Vec<MilestoneWakeup>, StoreError> {
    let mut query = db.prepare_cached(
        "SELECT w.id, w.project_id, w.milestone_id, m.title, m.target_kind, w.attempt,
                w.transition, w.cause_key, w.payload, w.created_at, w.settled_at, w.acknowledged_by
         FROM milestone_wakeups w
         JOIN milestones m ON m.project_id = w.project_id AND m.id = w.milestone_id
         WHERE w.project_id = ?1 AND w.milestone_id = ?2 AND w.settled_at IS NULL
         ORDER BY w.created_at ASC, w.rowid ASC",
    )?;
    decode_wakeup_rows(query.query_map(params![project, milestone_id], decode_wakeup_tuple)?)
}

type WakeupTuple = (
    String,
    String,
    String,
    String,
    String,
    i64,
    String,
    String,
    String,
    i64,
    Option<i64>,
    Option<String>,
);

fn decode_wakeup_tuple(row: &rusqlite::Row<'_>) -> rusqlite::Result<WakeupTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
    ))
}

fn decode_wakeup_rows(
    rows: impl Iterator<Item = rusqlite::Result<WakeupTuple>>,
) -> Result<Vec<MilestoneWakeup>, StoreError> {
    let mut out = Vec::new();
    for row in rows {
        let (
            id,
            project_id,
            milestone_id,
            milestone_title,
            target_kind,
            attempt,
            transition,
            cause_key,
            payload,
            created_at,
            settled_at,
            acknowledged_by,
        ) = row?;
        out.push(MilestoneWakeup {
            id,
            project_id,
            milestone_id,
            milestone_title,
            target_kind: MilestoneTargetKind::parse(&target_kind)?,
            attempt,
            transition: MilestoneWakeupTransition::parse(&transition)?,
            cause_key,
            payload: serde_json::from_str(&payload)?,
            created_at,
            settled_at,
            acknowledged_by,
        });
    }
    Ok(out)
}

fn is_member_complete(db: &Connection, project: &str, lane_key: &str) -> Result<bool, StoreError> {
    let Some(lane) = read::<Lane>(db, LaneRecord, project, lane_key)? else {
        return Ok(false);
    };
    if !matches!(lane.disposition, LaneDisposition::Done { .. }) {
        return Ok(false);
    }
    let sequence = read_sequence(db, project, lane_key)?;
    if sequence.revision == 0 || sequence.steps.is_empty() {
        return Ok(true);
    }
    if sequence.steps.iter().any(|step| step.status != "done") {
        return Ok(false);
    }
    let pending_checkin: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM checkpoint_checkins
         WHERE project_id = ?1 AND lane_key = ?2 AND revision = ?3 AND responded_at IS NULL)",
        params![project, lane_key, sequence.revision],
        |row| row.get(0),
    )?;
    Ok(!pending_checkin)
}

fn active_member_lanes(
    db: &Connection,
    project: &str,
    milestone_id: &str,
) -> Result<Vec<String>, StoreError> {
    let mut query = db.prepare_cached(
        "SELECT lane_key FROM milestone_lanes
         WHERE project_id = ?1 AND milestone_id = ?2 AND state = 'active'
         ORDER BY added_revision ASC, lane_key ASC",
    )?;
    let lanes = query
        .query_map(params![project, milestone_id], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(lanes)
}

fn all_active_members_complete(
    db: &Connection,
    project: &str,
    milestone_id: &str,
) -> Result<bool, StoreError> {
    let lanes = active_member_lanes(db, project, milestone_id)?;
    if lanes.is_empty() {
        return Ok(false);
    }
    for lane_key in lanes {
        if !is_member_complete(db, project, &lane_key)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn next_attempt_number(
    db: &Connection,
    project: &str,
    milestone_id: &str,
) -> Result<i64, StoreError> {
    let max_attempt: i64 = db.query_row(
        "SELECT coalesce(max(attempt), 0) FROM milestone_barriers
         WHERE project_id = ?1 AND milestone_id = ?2",
        params![project, milestone_id],
        |row| row.get(0),
    )?;
    Ok(max_attempt + 1)
}

fn member_summaries(
    db: &Connection,
    project: &str,
    milestone_id: &str,
) -> Result<Vec<Value>, StoreError> {
    let members = read_members(db, project, milestone_id)?;
    let mut summaries = Vec::new();
    for member in members {
        if member.state == super::milestone::MilestoneMemberState::Ended
            && member.ended_reason == Some(MilestoneMemberEndReason::Removed)
        {
            continue;
        }
        let lane = read::<Lane>(db, LaneRecord, project, &member.lane_key)?;
        summaries.push(json!({
            "laneKey": member.lane_key,
            "state": member.state,
            "laneStatus": member.lane_status.as_deref().unwrap_or("open"),
            "title": lane.as_ref().map(|l| l.document.title.as_str()),
            "aim": lane.as_ref().map(|l| l.document.aim.as_str()),
        }));
    }
    Ok(summaries)
}

fn open_papercuts_summary(db: &Connection, project: &str) -> Result<Vec<Value>, StoreError> {
    let items: Vec<Item> = list(db, ItemRecord, project)?;
    Ok(items
        .into_iter()
        .filter(|item| item.kind == ItemKind::Papercut && matches!(item.state, ItemState::Open))
        .map(|item| {
            json!({
                "id": item.id,
                "title": item.content.title,
                "lanes": item.content.lanes,
            })
        })
        .collect())
}

fn next_horizon_lanes_summary(db: &Connection, project: &str) -> Result<Vec<Value>, StoreError> {
    let plan: Plan = read(db, PlanRecord, project, project)?.unwrap_or_default();
    let mut out = Vec::new();
    for entry in plan.lanes {
        if entry.horizon != Horizon::Next {
            continue;
        }
        let lane = read::<Lane>(db, LaneRecord, project, &entry.key)?;
        let status = lane.as_ref().map_or("open", |l| match &l.disposition {
            LaneDisposition::Open => "open",
            LaneDisposition::Done { .. } => "done",
            LaneDisposition::Dropped { .. } => "dropped",
        });
        out.push(json!({
            "key": entry.key,
            "title": lane.as_ref().map(|l| l.document.title.as_str()),
            "aim": lane.as_ref().map(|l| l.document.aim.as_str()),
            "status": status,
            "doneWhen": entry.done_when,
            "statusNote": entry.status_note,
        }));
    }
    Ok(out)
}

struct MilestoneWakeupDraft<'a> {
    project: &'a str,
    milestone_id: &'a str,
    attempt: i64,
    transition: MilestoneWakeupTransition,
    cause_key: &'a str,
    payload: &'a Value,
    notice_text: &'a str,
    now: i64,
}

fn record_milestone_wakeup(
    tx: &Transaction<'_>,
    draft: &MilestoneWakeupDraft<'_>,
) -> Result<bool, StoreError> {
    let id = format!("{MILESTONE_WAKEUP_PREFIX}{}", uuid::Uuid::new_v4());
    let payload_str = serde_json::to_string(draft.payload)?;
    let changed = tx.execute(
        "INSERT INTO milestone_wakeups (
            id, project_id, milestone_id, attempt, transition, cause_key, payload, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (project_id, milestone_id, attempt, transition, cause_key) DO NOTHING",
        params![
            id,
            draft.project,
            draft.milestone_id,
            draft.attempt,
            draft.transition.as_str(),
            draft.cause_key,
            payload_str,
            draft.now
        ],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    insert_tell_in_tx(
        tx,
        draft.project,
        &TellSubmission {
            key: &id,
            sender: "",
            direct: None,
            from_project: draft.project,
            text: draft.notice_text,
            recorded_at: draft.now,
            no_live_planners: &[],
        },
        &id,
    )?;
    Ok(true)
}

fn settle_milestone_wakeups(
    tx: &Transaction<'_>,
    project: &str,
    milestone_id: &str,
    attempt: Option<i64>,
    transitions: &[MilestoneWakeupTransition],
    now: i64,
) -> Result<(), StoreError> {
    for transition in transitions {
        tx.execute(
            "UPDATE milestone_wakeups
             SET settled_at = coalesce(settled_at, ?1)
             WHERE project_id = ?2 AND milestone_id = ?3
               AND (?4 IS NULL OR attempt = ?4)
               AND transition = ?5 AND settled_at IS NULL",
            params![now, project, milestone_id, attempt, transition.as_str()],
        )?;
    }
    Ok(())
}

fn start_barrier_in_tx(
    tx: &Transaction<'_>,
    row: &MilestoneRow,
    new_revision: i64,
    now: i64,
    actor: &str,
) -> Result<i64, StoreError> {
    let attempt = next_attempt_number(tx, &row.project_id, &row.id)?;
    let (phase, next_status) = match row.target_kind {
        MilestoneTargetKind::MilestoneQa | MilestoneTargetKind::Release => {
            (MilestoneBarrierPhase::Qa, MilestoneStatus::Qa)
        }
        MilestoneTargetKind::Checkpoint => {
            (MilestoneBarrierPhase::CheckIn, MilestoneStatus::CheckIn)
        }
    };
    tx.execute(
        "INSERT INTO milestone_barriers (
            project_id, milestone_id, attempt, state, phase, created_at, updated_at
         ) VALUES (?1, ?2, ?3, 'running', ?4, ?5, ?5)",
        params![row.project_id, row.id, attempt, phase.as_str(), now],
    )?;
    tx.execute(
        "UPDATE milestones
         SET status = ?1, revision = ?2, actor = ?3, updated_at = ?4
         WHERE project_id = ?5 AND id = ?6",
        params![
            next_status.as_str(),
            new_revision,
            actor,
            now,
            row.project_id,
            row.id
        ],
    )?;
    emit_barrier_ready_wakeup(tx, row, attempt, phase, new_revision, now)?;
    Ok(attempt)
}

fn emit_barrier_ready_wakeup(
    tx: &Transaction<'_>,
    row: &MilestoneRow,
    attempt: i64,
    phase: MilestoneBarrierPhase,
    revision: i64,
    now: i64,
) -> Result<bool, StoreError> {
    let members = member_summaries(tx, &row.project_id, &row.id)?;
    match phase {
        MilestoneBarrierPhase::Qa => {
            let payload = json!({
                "milestoneId": row.id,
                "milestoneTitle": row.title,
                "targetKind": row.target_kind,
                "attempt": attempt,
                "phase": "qa",
                "reportLaneKey": row.report_lane_key,
                "members": members,
                "action": "Milestone barrier opened for QA. Nucleus will pin origin/main and admit the report-only Milestone QA task.",
            });
            let text = format!(
                "Milestone {} ({}) in project {} reached its completion barrier (attempt {}).\n\
                 Target: {:?}; QA phase started (report lane: {}). Nucleus is pinning origin/main and admitting the Milestone QA task.\n\n\
                 Inspect with `nucleus milestone.get {} {}`.",
                row.title,
                row.id,
                row.project_id,
                attempt,
                row.target_kind,
                row.report_lane_key.as_deref().unwrap_or("-"),
                row.project_id,
                row.id,
            );
            record_milestone_wakeup(
                tx,
                &MilestoneWakeupDraft {
                    project: &row.project_id,
                    milestone_id: &row.id,
                    attempt,
                    transition: MilestoneWakeupTransition::MilestoneBarrierReady,
                    cause_key: "barrier",
                    payload: &payload,
                    notice_text: &text,
                    now,
                },
            )
        }
        MilestoneBarrierPhase::CheckIn => {
            let open_papercuts = open_papercuts_summary(tx, &row.project_id)?;
            let next_lanes = next_horizon_lanes_summary(tx, &row.project_id)?;
            let payload = json!({
                "milestoneId": row.id,
                "milestoneTitle": row.title,
                "targetKind": row.target_kind,
                "attempt": attempt,
                "phase": "check_in",
                "waitingFor": "operator_conversation",
                "revision": revision,
                "members": members,
                "openPapercuts": open_papercuts,
                "nextLanes": next_lanes,
                "action": "Discuss this checkpoint milestone with the operator in this planner thread (no Inbox decision card is created), then record their decision with `milestone.close`.",
            });
            let text = format!(
                "Milestone check-in ready for {} ({}) in project {} (attempt {}, revision {}).\n\
                 All member lanes are complete. Hold this check-in conversation directly with the operator in this planner thread (no Inbox decision card was created).\n\
                 Members: {}\nOpen papercuts: {}\nNext-horizon lanes: {}\n\n\
                 After explicit operator confirmation, run `nucleus milestone.close {} {} {} --outcome checked|held|redirected --reason \"...\"`.",
                row.title,
                row.id,
                row.project_id,
                attempt,
                revision,
                payload["members"],
                payload["openPapercuts"],
                payload["nextLanes"],
                row.project_id,
                row.id,
                revision,
            );
            record_milestone_wakeup(
                tx,
                &MilestoneWakeupDraft {
                    project: &row.project_id,
                    milestone_id: &row.id,
                    attempt,
                    transition: MilestoneWakeupTransition::MilestoneBarrierReady,
                    cause_key: "barrier",
                    payload: &payload,
                    notice_text: &text,
                    now,
                },
            )
        }
    }
}

pub(super) fn maybe_start_barrier_after_activate(
    tx: &Transaction<'_>,
    project: &str,
    milestone_id: &str,
    new_revision: i64,
    at_ms: i64,
    actor: &str,
) -> Result<bool, StoreError> {
    if !all_active_members_complete(tx, project, milestone_id)? {
        return Ok(false);
    }
    let row = read_milestone_row(tx, project, milestone_id)?.ok_or(StoreError::PlanningMissing)?;
    start_barrier_in_tx(tx, &row, new_revision, at_ms, actor)?;
    Ok(true)
}

pub(super) fn on_lane_status_changed(
    tx: &Transaction<'_>,
    project: &str,
    lane_key: &str,
    disposition: &LaneDisposition,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    let at_ms = i64::try_from(stamp.at_ms).map_err(|_| StoreError::PlanningInput)?;
    let milestone_id: Option<String> = tx
        .query_row(
            "SELECT m.id FROM milestone_lanes ml
             JOIN milestones m ON m.project_id = ml.project_id AND m.id = ml.milestone_id
             WHERE ml.project_id = ?1 AND ml.lane_key = ?2 AND ml.state = 'active'
               AND m.status IN ('open', 'qa', 'check_in')",
            params![project, lane_key],
            |row| row.get(0),
        )
        .optional()?;
    let Some(milestone_id) = milestone_id else {
        return Ok(());
    };
    let row = read_milestone_row(tx, project, &milestone_id)?.ok_or(StoreError::PlanningMissing)?;
    match row.status {
        MilestoneStatus::Open => {
            if matches!(disposition, LaneDisposition::Done { .. })
                && all_active_members_complete(tx, project, &milestone_id)?
            {
                let next_rev = row.revision + 1;
                start_barrier_in_tx(tx, &row, next_rev, at_ms, stamp.actor)?;
                record_milestone_history(
                    tx,
                    &super::milestone::MilestoneHistoryMeta {
                        project,
                        id: &milestone_id,
                        action: "barrier_started",
                        receipt_id: "engine-barrier",
                        request_id: None,
                        lane_key: Some(lane_key),
                        reason: Some("All member lanes reached completion"),
                        stamp,
                    },
                )?;
            }
        }
        MilestoneStatus::Qa | MilestoneStatus::CheckIn => {
            let retired_cause = match disposition {
                LaneDisposition::Open => Some(MilestoneRetiredCause::MemberReopened),
                LaneDisposition::Dropped { .. } => Some(MilestoneRetiredCause::MemberDropped),
                LaneDisposition::Done { .. } => None,
            };
            if let Some(retired_cause) = retired_cause {
                retire_running_attempt(tx, &row, retired_cause, lane_key, at_ms, stamp)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn retire_running_attempt(
    tx: &Transaction<'_>,
    row: &MilestoneRow,
    retired_cause: MilestoneRetiredCause,
    lane_key: &str,
    at_ms: i64,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    let attempt: Option<i64> = tx
        .query_row(
            "SELECT attempt FROM milestone_barriers
             WHERE project_id = ?1 AND milestone_id = ?2 AND state = 'running'",
            params![row.project_id, row.id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(attempt) = attempt else {
        return Ok(());
    };
    tx.execute(
        "UPDATE milestone_barriers
         SET state = 'retired', retired_cause = ?1, closed_at = ?2, updated_at = ?2
         WHERE project_id = ?3 AND milestone_id = ?4 AND attempt = ?5 AND state = 'running'",
        params![
            retired_cause.as_str(),
            at_ms,
            row.project_id,
            row.id,
            attempt
        ],
    )?;
    settle_milestone_wakeups(
        tx,
        &row.project_id,
        &row.id,
        Some(attempt),
        &[
            MilestoneWakeupTransition::MilestoneBarrierReady,
            MilestoneWakeupTransition::MilestoneQaReported,
            MilestoneWakeupTransition::MilestoneCheckinRaised,
        ],
        at_ms,
    )?;
    let next_revision = row.revision + 1;
    tx.execute(
        "UPDATE milestones SET status = 'open', revision = ?1, actor = ?2, updated_at = ?3
         WHERE project_id = ?4 AND id = ?5",
        params![next_revision, stamp.actor, at_ms, row.project_id, row.id],
    )?;
    let cause_key = format!("retired:{}:{lane_key}", retired_cause.as_str());
    let payload = json!({
        "milestoneId": row.id,
        "milestoneTitle": row.title,
        "attempt": attempt,
        "retiredCause": retired_cause,
        "laneKey": lane_key,
        "revision": next_revision,
        "action": "A member lane left done, retiring the running barrier attempt and returning the milestone to open.",
    });
    let text = format!(
        "Milestone {} ({}) attempt {} retired ({}) because member lane `{}` left done.\n\
         Milestone returned to `open` at revision {}. Complete or remove the member before starting a fresh attempt.",
        row.title,
        row.id,
        attempt,
        retired_cause.as_str(),
        lane_key,
        next_revision,
    );
    record_milestone_wakeup(
        tx,
        &MilestoneWakeupDraft {
            project: &row.project_id,
            milestone_id: &row.id,
            attempt,
            transition: MilestoneWakeupTransition::MilestoneAttemptRetired,
            cause_key: &cause_key,
            payload: &payload,
            notice_text: &text,
            now: at_ms,
        },
    )?;
    record_milestone_history(
        tx,
        &super::milestone::MilestoneHistoryMeta {
            project: &row.project_id,
            id: &row.id,
            action: "attempt_retired",
            receipt_id: "engine-retire",
            request_id: None,
            lane_key: Some(lane_key),
            reason: Some(retired_cause.as_str()),
            stamp,
        },
    )?;
    Ok(())
}

pub(super) fn record_settled_on_cancel(
    tx: &Transaction<'_>,
    project: &str,
    milestone_id: &str,
    new_revision: i64,
    reason: &str,
    actor: &str,
    at_ms: i64,
) -> Result<(), StoreError> {
    let latest_attempt: Option<i64> = tx
        .query_row(
            "SELECT max(attempt) FROM milestone_barriers WHERE project_id = ?1 AND milestone_id = ?2",
            params![project, milestone_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let attempt = latest_attempt.unwrap_or(0);
    settle_milestone_wakeups(
        tx,
        project,
        milestone_id,
        None,
        &[
            MilestoneWakeupTransition::MilestoneBarrierReady,
            MilestoneWakeupTransition::MilestoneQaReported,
            MilestoneWakeupTransition::MilestoneQaFailed,
            MilestoneWakeupTransition::MilestoneAttemptRetired,
            MilestoneWakeupTransition::MilestoneRedirected,
            MilestoneWakeupTransition::MilestoneCheckinRaised,
        ],
        at_ms,
    )?;
    emit_settled_wakeup(
        tx,
        project,
        milestone_id,
        attempt,
        new_revision,
        MilestoneOutcome::Cancelled,
        reason,
        None,
        actor,
        at_ms,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "settlement wakeup collects members, QA, papercuts, and next lanes into one payload"
)]
fn emit_settled_wakeup(
    tx: &Transaction<'_>,
    project: &str,
    milestone_id: &str,
    attempt: i64,
    revision: i64,
    outcome: MilestoneOutcome,
    reason: &str,
    relayed: Option<&str>,
    actor: &str,
    at_ms: i64,
) -> Result<(), StoreError> {
    let row = read_milestone_row(tx, project, milestone_id)?.ok_or(StoreError::PlanningMissing)?;
    let barriers = read_barriers(tx, project, milestone_id)?;
    let qa = barriers
        .last()
        .filter(|b| b.pin_sha.is_some() || b.verdict.is_some())
        .map(|b| {
            json!({
                "attempt": b.attempt,
                "pinSha": b.pin_sha,
                "qaTaskId": b.qa_task_id,
                "verdict": b.verdict,
                "artifact": b.verdict_artifact,
            })
        });
    let members = member_summaries(tx, project, milestone_id)?;
    let open_papercuts = open_papercuts_summary(tx, project)?;
    let next_lanes = next_horizon_lanes_summary(tx, project)?;
    let outcome_str = match outcome {
        MilestoneOutcome::Passed => "passed",
        MilestoneOutcome::ReleaseApproved => "release_approved",
        MilestoneOutcome::Checked => "checked",
        MilestoneOutcome::Held => "held",
        MilestoneOutcome::Cancelled => "cancelled",
    };
    let action = match outcome {
        MilestoneOutcome::ReleaseApproved => {
            "Release Readiness approved by the operator. Proceed with the release pipeline at the pinned SHA on the operator's instruction (Effigy's publish checkpoint still gates tag/publish), then review open papercuts and next-horizon lanes to propose the next milestone."
        }
        _ => {
            "Review milestone outcomes, open papercuts, and next-horizon lanes, then propose the next milestone to the operator."
        }
    };
    let payload = json!({
        "milestoneId": row.id,
        "milestoneTitle": row.title,
        "targetKind": row.target_kind,
        "attempt": attempt,
        "revision": revision,
        "outcome": outcome_str,
        "reason": reason,
        "relayed": relayed,
        "actor": actor,
        "members": members,
        "qa": qa,
        "openPapercuts": open_papercuts,
        "nextLanes": next_lanes,
        "action": action,
    });
    let text = format!(
        "Milestone {} ({}) in project {} settled with outcome `{}` (reason: {}).\n\
         {}\n\n\
         Members: {}\nOpen papercuts: {}\nNext-horizon lanes: {}",
        row.title,
        row.id,
        project,
        outcome_str,
        reason,
        action,
        payload["members"],
        payload["openPapercuts"],
        payload["nextLanes"],
    );
    let cause_key = format!("settled:{outcome_str}:{revision}");
    record_milestone_wakeup(
        tx,
        &MilestoneWakeupDraft {
            project,
            milestone_id,
            attempt,
            transition: MilestoneWakeupTransition::MilestoneSettled,
            cause_key: &cause_key,
            payload: &payload,
            notice_text: &text,
            now: at_ms,
        },
    )?;
    Ok(())
}

impl Store {
    /// Close or redirect a milestone in `check_in` after operator–planner conversation.
    ///
    /// # Errors
    /// Returns an error if the milestone is missing, revision is stale, the milestone
    /// is not in `check_in` (`stale_attempt`), `outcome` does not match `target_kind`,
    /// or `reason` / `relayed` is invalid.
    pub fn close_milestone(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        input: &CloseMilestoneInput,
        request_id: Option<&str>,
        stamp: WriteAt<'_>,
    ) -> Result<MilestoneWriteResult, StoreError> {
        let request_id = validate_request_id(request_id)?;
        if input.reason.trim().is_empty() || input.reason.len() > MAX_TEXT_BYTES {
            return Err(StoreError::PlanningInput);
        }
        if let Some(relayed) = input.relayed.as_deref()
            && (relayed.trim().is_empty() || relayed.len() > MAX_TEXT_BYTES)
        {
            return Err(StoreError::PlanningInput);
        }
        let request_digest = hash_request_digest(&(
            "close",
            id,
            expected_revision,
            input.outcome,
            &input.reason,
            &input.relayed,
        ))?;
        let tx = self.write_transaction()?;
        let (row, at_ms, next_revision, recovery_key) = match prepare_revision_write(
            &tx,
            &super::milestone::RevisionWriteSpec {
                project,
                milestone_id: id,
                expected_revision,
                operation: "close",
                request_id,
                request_digest: &request_digest,
                stamp,
            },
        )? {
            super::milestone::PreparedRevisionWrite::Replayed(replayed) => return Ok(*replayed),
            super::milestone::PreparedRevisionWrite::Ready {
                row,
                at_ms,
                next_revision,
                recovery_key,
            } => (row, at_ms, next_revision, recovery_key),
        };
        if row.target_kind == MilestoneTargetKind::MilestoneQa {
            return Err(StoreError::MilestoneRule(
                "milestone_qa settles automatically when its QA report is accepted",
            ));
        }
        if row.status != MilestoneStatus::CheckIn {
            return Err(StoreError::MilestoneStaleAttempt {
                current: row.revision,
            });
        }
        let attempt: i64 = tx
            .query_row(
                "SELECT attempt FROM milestone_barriers
                 WHERE project_id = ?1 AND milestone_id = ?2 AND state = 'running' AND phase = 'check_in'",
                params![project, id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(StoreError::MilestoneStaleAttempt {
                current: row.revision,
            })?;
        let close_outcome = resolve_close_outcome(row.target_kind, input.outcome)?;
        apply_close_outcome(
            &tx,
            &row,
            attempt,
            next_revision,
            close_outcome,
            input,
            stamp.actor,
            at_ms,
        )?;

        let result = finish_milestone_write(
            &tx,
            &ReceiptInsert {
                project,
                request_id,
                recovery_key: recovery_key.as_deref(),
                operation: "close",
                milestone_id: id,
                expected_revision: Some(expected_revision),
                request_digest: &request_digest,
                lane_key: None,
                reason: Some(&input.reason),
                stamp,
            },
        )?;
        tx.commit()?;
        Ok(result)
    }
}

fn resolve_close_outcome(
    target_kind: MilestoneTargetKind,
    requested: Option<MilestoneCloseOutcome>,
) -> Result<MilestoneCloseOutcome, StoreError> {
    match (target_kind, requested) {
        (MilestoneTargetKind::Checkpoint, None) => Ok(MilestoneCloseOutcome::Checked),
        (
            MilestoneTargetKind::Release,
            Some(
                outcome @ (MilestoneCloseOutcome::ReleaseApproved
                | MilestoneCloseOutcome::Held
                | MilestoneCloseOutcome::Redirected),
            ),
        )
        | (
            MilestoneTargetKind::Checkpoint,
            Some(
                outcome @ (MilestoneCloseOutcome::Checked
                | MilestoneCloseOutcome::Held
                | MilestoneCloseOutcome::Redirected),
            ),
        ) => Ok(outcome),
        _ => Err(StoreError::PlanningInput),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "close outcome updates barrier, wakeups, memberships, and milestone status atomically"
)]
fn apply_close_outcome(
    tx: &Transaction<'_>,
    row: &MilestoneRow,
    attempt: i64,
    next_revision: i64,
    close_outcome: MilestoneCloseOutcome,
    input: &CloseMilestoneInput,
    actor: &str,
    at_ms: i64,
) -> Result<(), StoreError> {
    let project = &row.project_id;
    let id = &row.id;
    tx.execute(
        "UPDATE milestone_barriers
         SET state = 'closed', cause = ?1, closed_at = ?2, updated_at = ?2
         WHERE project_id = ?3 AND milestone_id = ?4 AND attempt = ?5 AND state = 'running'",
        params![close_outcome.as_str(), at_ms, project, id, attempt],
    )?;
    settle_milestone_wakeups(
        tx,
        project,
        id,
        None,
        &[
            MilestoneWakeupTransition::MilestoneBarrierReady,
            MilestoneWakeupTransition::MilestoneQaReported,
            MilestoneWakeupTransition::MilestoneQaFailed,
            MilestoneWakeupTransition::MilestoneAttemptRetired,
            MilestoneWakeupTransition::MilestoneRedirected,
            MilestoneWakeupTransition::MilestoneCheckinRaised,
        ],
        at_ms,
    )?;

    if close_outcome == MilestoneCloseOutcome::Redirected {
        tx.execute(
            "UPDATE milestones
             SET status = 'draft', revision = ?1, actor = ?2, updated_at = ?3
             WHERE project_id = ?4 AND id = ?5",
            params![next_revision, actor, at_ms, project, id],
        )?;
        let members = member_summaries(tx, project, id)?;
        let payload = json!({
            "milestoneId": row.id,
            "milestoneTitle": row.title,
            "targetKind": row.target_kind,
            "attempt": attempt,
            "revision": next_revision,
            "reason": input.reason,
            "relayed": input.relayed,
            "actor": actor,
            "members": members,
            "action": "Milestone redirected to draft. Revise scope or members, then activate when ready.",
        });
        let text = format!(
            "Milestone {} ({}) in project {} was redirected to `draft` (revision {}): {}.\n\
             Update scope or member lanes in draft and run `nucleus milestone.activate {} {} <rev>` when ready.",
            row.title, row.id, project, next_revision, input.reason, project, row.id,
        );
        record_milestone_wakeup(
            tx,
            &MilestoneWakeupDraft {
                project,
                milestone_id: id,
                attempt,
                transition: MilestoneWakeupTransition::MilestoneRedirected,
                cause_key: &format!("redirected:{next_revision}"),
                payload: &payload,
                notice_text: &text,
                now: at_ms,
            },
        )?;
        return Ok(());
    }

    let (outcome, outcome_str) = match close_outcome {
        MilestoneCloseOutcome::ReleaseApproved => {
            (MilestoneOutcome::ReleaseApproved, "release_approved")
        }
        MilestoneCloseOutcome::Checked => (MilestoneOutcome::Checked, "checked"),
        MilestoneCloseOutcome::Held => (MilestoneOutcome::Held, "held"),
        MilestoneCloseOutcome::Redirected => unreachable!(),
    };
    tx.execute(
        "UPDATE milestone_lanes
         SET state = 'ended', ended_at = ?1, ended_reason = 'settled', ended_by = ?2, reason = ?3
         WHERE project_id = ?4 AND milestone_id = ?5 AND state = 'active'",
        params![at_ms, actor, input.reason, project, id],
    )?;
    tx.execute(
        "UPDATE milestones
         SET status = 'settled', outcome = ?1, settled_at = ?2,
             revision = ?3, actor = ?4, updated_at = ?2
         WHERE project_id = ?5 AND id = ?6",
        params![outcome_str, at_ms, next_revision, actor, project, id],
    )?;
    emit_settled_wakeup(
        tx,
        project,
        id,
        attempt,
        next_revision,
        outcome,
        &input.reason,
        input.relayed.as_deref(),
        actor,
        at_ms,
    )?;
    Ok(())
}

impl Store {
    /// List unresolved milestone wakeups for one project.
    ///
    /// # Errors
    /// Returns an error if the wakeup records cannot be read.
    pub fn pending_milestone_wakeups(
        &self,
        project: &str,
    ) -> Result<Vec<MilestoneWakeup>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT w.id, w.project_id, w.milestone_id, m.title, m.target_kind, w.attempt,
                    w.transition, w.cause_key, w.payload, w.created_at, w.settled_at, w.acknowledged_by
             FROM milestone_wakeups w
             JOIN milestones m ON m.project_id = w.project_id AND m.id = w.milestone_id
             WHERE w.project_id = ?1 AND w.settled_at IS NULL
             ORDER BY w.created_at ASC, w.rowid ASC",
        )?;
        decode_wakeup_rows(query.query_map([project], decode_wakeup_tuple)?)
    }

    /// Acknowledge handling of a milestone wakeup without granting execution authority.
    ///
    /// # Errors
    /// Returns an error if the wakeup ID is missing in the project.
    pub fn acknowledge_milestone_wakeup(
        &mut self,
        project: &str,
        id: &str,
        stamp: WriteAt<'_>,
    ) -> Result<(), StoreError> {
        let now = i64::try_from(stamp.at_ms).map_err(|_| StoreError::PlanningInput)?;
        let tx = self.write_transaction()?;
        if tx.execute(
            "UPDATE milestone_wakeups
             SET settled_at = coalesce(settled_at, ?1),
                 acknowledged_by = coalesce(acknowledged_by, ?2)
             WHERE project_id = ?3 AND id = ?4",
            params![now, stamp.actor, project, id],
        )? != 1
        {
            return Err(StoreError::PlanningMissing);
        }
        tx.commit()?;
        Ok(())
    }

    /// Recheck whether a queued T3 milestone wakeup is still owed before sending it.
    ///
    /// # Errors
    /// Returns an error if the wakeup state cannot be checked.
    pub fn milestone_wakeup_owed(&mut self, id: &str, at_ms: i64) -> Result<bool, StoreError> {
        let tx = self.write_transaction()?;
        let row: Option<(String, String, i64, String)> = tx
            .query_row(
                "SELECT project_id, milestone_id, attempt, transition
                 FROM milestone_wakeups WHERE id = ?1 AND settled_at IS NULL",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((project, milestone_id, attempt, transition)) = row else {
            return Ok(false);
        };
        let transition = MilestoneWakeupTransition::parse(&transition)?;
        let owed = match transition {
            MilestoneWakeupTransition::MilestoneBarrierReady
            | MilestoneWakeupTransition::MilestoneQaReported
            | MilestoneWakeupTransition::MilestoneCheckinRaised => {
                let running: Option<(String, Option<String>)> = tx
                    .query_row(
                        "SELECT b.phase, b.qa_task_id
                         FROM milestone_barriers b
                         JOIN milestones m ON m.project_id = b.project_id AND m.id = b.milestone_id
                         WHERE b.project_id = ?1 AND b.milestone_id = ?2 AND b.attempt = ?3
                           AND b.state = 'running' AND m.status IN ('qa', 'check_in')",
                        params![project, milestone_id, attempt],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                match (transition, running) {
                    (MilestoneWakeupTransition::MilestoneBarrierReady, Some(_)) => true,
                    (MilestoneWakeupTransition::MilestoneCheckinRaised, Some((phase, _))) => {
                        phase == "check_in"
                    }
                    (
                        MilestoneWakeupTransition::MilestoneQaReported,
                        Some((phase, Some(task_id))),
                    ) => {
                        phase == "qa"
                            && load(&tx, &task_id)?
                                .is_some_and(|row| row.task.phase() == Phase::ReportReady)
                    }
                    _ => false,
                }
            }
            MilestoneWakeupTransition::MilestoneQaFailed
            | MilestoneWakeupTransition::MilestoneRedirected
            | MilestoneWakeupTransition::MilestoneAttemptRetired
            | MilestoneWakeupTransition::MilestoneSettled => true,
        };
        if !owed {
            tx.execute(
                "UPDATE milestone_wakeups
                 SET settled_at = ?1, acknowledged_by = 'engine'
                 WHERE id = ?2 AND settled_at IS NULL",
                params![at_ms, id],
            )?;
        }
        tx.commit()?;
        Ok(owed)
    }

    /// Running `qa`-phase barriers in active projects that do not yet have an admitted QA task.
    ///
    /// # Errors
    /// Returns an error if the barrier tables cannot be read.
    pub fn pending_milestone_qa_admissions(
        &self,
        active_project: impl Fn(&str) -> bool,
    ) -> Result<Vec<PendingMilestoneQaAdmission>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT m.project_id, m.id, b.attempt, m.title, m.scope, m.target_kind,
                    m.report_lane_key, b.pin_sha
             FROM milestone_barriers b
             JOIN milestones m ON m.project_id = b.project_id AND m.id = b.milestone_id
             WHERE b.state = 'running' AND b.phase = 'qa' AND b.qa_task_id IS NULL
               AND m.status = 'qa'
             ORDER BY b.created_at ASC, m.id ASC",
        )?;
        let rows = query
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::new();
        for (
            project_id,
            milestone_id,
            attempt,
            title,
            scope,
            target_kind,
            report_lane_key,
            pin_sha,
        ) in rows
        {
            if !active_project(&project_id) {
                continue;
            }
            let Some(report_lane_key) = report_lane_key else {
                continue;
            };
            let members = active_member_lanes(&self.connection, &project_id, &milestone_id)?;
            out.push(PendingMilestoneQaAdmission {
                project_id,
                milestone_id,
                attempt,
                title,
                scope,
                target_kind: MilestoneTargetKind::parse(&target_kind)?,
                report_lane_key,
                pin_sha,
                members,
            });
        }
        Ok(out)
    }

    /// Look up an existing task admitted for this project with the given milestone
    /// admission key (`milestone:<project>:<id>:<attempt>`).
    ///
    /// # Errors
    /// Returns an error if the task table cannot be queried.
    pub fn existing_milestone_qa_task(
        &self,
        project: &str,
        admission_key: &str,
    ) -> Result<Option<String>, StoreError> {
        Ok(self
            .connection
            .query_row(
                "SELECT id FROM tasks
                 WHERE json_extract(report_task, '$.project') = ?1 AND reference = ?2
                 ORDER BY id ASC LIMIT 1",
                params![project, admission_key],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Persist the fixed `pin_sha` on a running `qa`-phase barrier attempt if unset.
    ///
    /// # Errors
    /// Returns an error if the database update fails.
    pub fn record_milestone_qa_pin(
        &mut self,
        project: &str,
        milestone_id: &str,
        attempt: i64,
        pin_sha: &str,
        at_ms: u64,
    ) -> Result<bool, StoreError> {
        let now = i64::try_from(at_ms).map_err(|_| StoreError::PlanningInput)?;
        let tx = self.write_transaction()?;
        let updated = tx.execute(
            "UPDATE milestone_barriers
             SET pin_sha = ?1, updated_at = ?2
             WHERE project_id = ?3 AND milestone_id = ?4 AND attempt = ?5
               AND state = 'running' AND phase = 'qa' AND pin_sha IS NULL",
            params![pin_sha, now, project, milestone_id, attempt],
        )?;
        tx.commit()?;
        Ok(updated == 1)
    }

    /// Link an already-admitted QA task to its running barrier attempt without admitting a duplicate.
    ///
    /// # Errors
    /// Returns an error if the database update fails.
    pub fn link_existing_milestone_qa_task(
        &mut self,
        project: &str,
        milestone_id: &str,
        attempt: i64,
        pin_sha: Option<&str>,
        qa_task_id: &str,
        at_ms: u64,
    ) -> Result<bool, StoreError> {
        let now = i64::try_from(at_ms).map_err(|_| StoreError::PlanningInput)?;
        let tx = self.write_transaction()?;
        let updated = tx.execute(
            "UPDATE milestone_barriers
             SET pin_sha = coalesce(pin_sha, ?1), qa_task_id = ?2, updated_at = ?3
             WHERE project_id = ?4 AND milestone_id = ?5 AND attempt = ?6
               AND state = 'running' AND phase = 'qa' AND qa_task_id IS NULL",
            params![pin_sha, qa_task_id, now, project, milestone_id, attempt],
        )?;
        tx.commit()?;
        Ok(updated == 1)
    }

    /// Atomically admit a report-only QA task and link it to the running barrier attempt.
    ///
    /// Returns `None` if the barrier attempt is no longer running or already has a QA task.
    ///
    /// # Errors
    /// Returns an error if admission fails or the database write fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "atomic QA task admission binds milestone attempt, pin, task, and audit event"
    )]
    pub fn admit_milestone_qa_task(
        &mut self,
        project: &str,
        milestone_id: &str,
        attempt: i64,
        pin_sha: &str,
        task: &Task,
        event: &EventDraft,
        facts: TaskAdmissionFacts<'_>,
        at_ms: u64,
    ) -> Result<Option<i64>, StoreError> {
        let now = i64::try_from(at_ms).map_err(|_| StoreError::PlanningInput)?;
        let tx = self.write_transaction()?;
        let barrier: Option<(Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT b.pin_sha, b.qa_task_id
                 FROM milestone_barriers b
                 JOIN milestones m ON m.project_id = b.project_id AND m.id = b.milestone_id
                 WHERE b.project_id = ?1 AND b.milestone_id = ?2 AND b.attempt = ?3
                   AND b.state = 'running' AND b.phase = 'qa' AND m.status = 'qa'",
                params![project, milestone_id, attempt],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((existing_pin, existing_task)) = barrier else {
            return Ok(None);
        };
        if existing_task.is_some() {
            return Ok(None);
        }
        if existing_pin.as_deref().is_some_and(|pin| pin != pin_sha) {
            return Err(StoreError::MilestoneRule(
                "barrier attempt already pinned a different commit",
            ));
        }
        if let Some(found) = tx
            .query_row(
                "SELECT id FROM tasks
                 WHERE json_extract(report_task, '$.project') = ?1 AND reference = ?2
                 ORDER BY id ASC LIMIT 1",
                params![project, &task.identity().reference],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            tx.execute(
                "UPDATE milestone_barriers
                 SET pin_sha = coalesce(pin_sha, ?1), qa_task_id = ?2, updated_at = ?3
                 WHERE project_id = ?4 AND milestone_id = ?5 AND attempt = ?6",
                params![pin_sha, found, now, project, milestone_id, attempt],
            )?;
            tx.commit()?;
            return Ok(None);
        }
        let number = admit(&tx, task, event, facts)?;
        tx.execute(
            "UPDATE milestone_barriers
             SET pin_sha = coalesce(pin_sha, ?1), qa_task_id = ?2, updated_at = ?3
             WHERE project_id = ?4 AND milestone_id = ?5 AND attempt = ?6",
            params![
                pin_sha,
                &task.identity().id,
                now,
                project,
                milestone_id,
                attempt
            ],
        )?;
        record_milestone_history(
            &tx,
            &super::milestone::MilestoneHistoryMeta {
                project,
                id: milestone_id,
                action: "qa_admitted",
                receipt_id: &task.identity().id,
                request_id: None,
                lane_key: None,
                reason: Some(pin_sha),
                stamp: WriteAt {
                    actor: "Nucleus",
                    at_ms,
                },
            },
        )?;
        tx.commit()?;
        Ok(Some(number))
    }

    /// Reconcile milestone barriers, member completion, missing wakeups, and linked QA tasks.
    ///
    /// # Errors
    /// Returns an error if milestone or task records cannot be read or updated.
    pub fn reconcile_milestones_store(
        &mut self,
        at_ms: u64,
        active_project: impl Fn(&str) -> bool,
    ) -> Result<bool, StoreError> {
        let now = i64::try_from(at_ms).map_err(|_| StoreError::PlanningInput)?;
        let candidates: Vec<(String, String)> = {
            let mut query = self.connection.prepare_cached(
                "SELECT project_id, id FROM milestones
                 WHERE status IN ('open', 'qa', 'check_in')
                 ORDER BY created_at ASC, id ASC",
            )?;
            query
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut changed = false;
        let stamp = WriteAt {
            actor: "Nucleus",
            at_ms,
        };
        for (project, id) in candidates
            .into_iter()
            .filter(|(project, _)| active_project(project))
        {
            let tx = self.write_transaction()?;
            let Some(row) = read_milestone_row(&tx, &project, &id)? else {
                continue;
            };
            let step_changed = reconcile_one_milestone(&tx, &row, now, stamp)?;
            tx.commit()?;
            changed |= step_changed;
        }
        Ok(changed)
    }
}

fn reconcile_one_milestone(
    tx: &Transaction<'_>,
    row: &MilestoneRow,
    now: i64,
    stamp: WriteAt<'_>,
) -> Result<bool, StoreError> {
    match row.status {
        MilestoneStatus::Open => {
            if all_active_members_complete(tx, &row.project_id, &row.id)? {
                let next_rev = row.revision + 1;
                start_barrier_in_tx(tx, row, next_rev, now, stamp.actor)?;
                record_milestone_history(
                    tx,
                    &super::milestone::MilestoneHistoryMeta {
                        project: &row.project_id,
                        id: &row.id,
                        action: "barrier_started",
                        receipt_id: "engine-barrier",
                        request_id: None,
                        lane_key: None,
                        reason: Some("All member lanes reached completion"),
                        stamp,
                    },
                )?;
                return Ok(true);
            }
            Ok(false)
        }
        MilestoneStatus::Qa | MilestoneStatus::CheckIn => {
            if let Some((lane_key, cause)) = first_incomplete_member(tx, &row.project_id, &row.id)?
            {
                retire_running_attempt(tx, row, cause, &lane_key, now, stamp)?;
                return Ok(true);
            }
            let running: Option<(i64, String, Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT attempt, phase, pin_sha, qa_task_id
                     FROM milestone_barriers
                     WHERE project_id = ?1 AND milestone_id = ?2 AND state = 'running'",
                    params![row.project_id, row.id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let Some((attempt, phase_str, pin_sha, qa_task_id)) = running else {
                return Ok(false);
            };
            let phase = MilestoneBarrierPhase::parse(&phase_str)?;
            let mut changed =
                emit_barrier_ready_wakeup(tx, row, attempt, phase, row.revision, now)?;
            if phase == MilestoneBarrierPhase::Qa
                && let Some(task_id) = qa_task_id
            {
                changed |=
                    reconcile_qa_task(tx, row, attempt, pin_sha.as_deref(), &task_id, now, stamp)?;
            } else if phase == MilestoneBarrierPhase::CheckIn
                && row.target_kind == MilestoneTargetKind::Release
            {
                changed |= ensure_release_readiness_wakeup(tx, row, attempt, now)?;
            }
            Ok(changed)
        }
        _ => Ok(false),
    }
}

fn first_incomplete_member(
    db: &Connection,
    project: &str,
    milestone_id: &str,
) -> Result<Option<(String, MilestoneRetiredCause)>, StoreError> {
    for lane_key in active_member_lanes(db, project, milestone_id)? {
        if !is_member_complete(db, project, &lane_key)? {
            let dropped = read::<Lane>(db, LaneRecord, project, &lane_key)?
                .is_some_and(|lane| matches!(lane.disposition, LaneDisposition::Dropped { .. }));
            let cause = if dropped {
                MilestoneRetiredCause::MemberDropped
            } else {
                MilestoneRetiredCause::MemberReopened
            };
            return Ok(Some((lane_key, cause)));
        }
    }
    Ok(None)
}

fn reconcile_qa_task(
    tx: &Transaction<'_>,
    row: &MilestoneRow,
    attempt: i64,
    pin_sha: Option<&str>,
    task_id: &str,
    now: i64,
    stamp: WriteAt<'_>,
) -> Result<bool, StoreError> {
    let Some(task_row) = load(tx, task_id)? else {
        return Ok(false);
    };
    let task = &task_row.task;
    let task_ref = task_row.reference().into_owned();
    match task.phase() {
        Phase::ReportReady => {
            record_qa_reported(tx, row, attempt, pin_sha, task_id, &task_ref, task, now)
        }
        Phase::Done => accept_qa_done(tx, row, attempt, pin_sha, task_id, task, now, stamp),
        Phase::Cancelled => fail_qa_cancelled(tx, row, attempt, pin_sha, task_id, now, stamp),
        _ => Ok(false),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "QA report wakeup forwards task reference and artifact context"
)]
fn record_qa_reported(
    tx: &Transaction<'_>,
    row: &MilestoneRow,
    attempt: i64,
    pin_sha: Option<&str>,
    task_id: &str,
    task_ref: &str,
    task: &crate::Task,
    now: i64,
) -> Result<bool, StoreError> {
    let Some(report) = task.report_task() else {
        return Ok(false);
    };
    let Some(delivery) = &report.delivery else {
        return Ok(false);
    };
    let (cause_key, artifact_json) = if let Some(artifact) = &delivery.artifact {
        (
            format!("reported:v{}:{}", artifact.version, artifact.digest),
            json!(artifact),
        )
    } else {
        ("reported:text".to_owned(), Value::Null)
    };
    let payload = json!({
        "milestoneId": row.id,
        "milestoneTitle": row.title,
        "targetKind": row.target_kind,
        "attempt": attempt,
        "pinSha": pin_sha,
        "qaTaskId": task_id,
        "qaTaskReference": task_ref,
        "artifact": artifact_json,
        "action": "Inspect the QA record in the delivery lane and run `nucleus complete` with its exact artifact version and digest, or `nucleus move ... work` if unfinished.",
    });
    let text = format!(
        "Milestone QA report ready for {} ({}) attempt {} (task {}).\n\
         Inspect the delivery lane and run `nucleus complete` with the exact artifact version and digest.",
        row.title, row.id, attempt, task_ref,
    );
    record_milestone_wakeup(
        tx,
        &MilestoneWakeupDraft {
            project: &row.project_id,
            milestone_id: &row.id,
            attempt,
            transition: MilestoneWakeupTransition::MilestoneQaReported,
            cause_key: &cause_key,
            payload: &payload,
            notice_text: &text,
            now,
        },
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "QA acceptance reads lane artifact and applies verdict transition"
)]
fn accept_qa_done(
    tx: &Transaction<'_>,
    row: &MilestoneRow,
    attempt: i64,
    pin_sha: Option<&str>,
    task_id: &str,
    task: &crate::Task,
    now: i64,
    stamp: WriteAt<'_>,
) -> Result<bool, StoreError> {
    let Some(report) = task.report_task() else {
        return Ok(false);
    };
    let Some(acceptance) = &report.acceptance else {
        return Ok(false);
    };
    let Some(pin_sha) = pin_sha else {
        return Ok(false);
    };
    let lane_doc = read_lane_version_in_tx(
        tx,
        &row.project_id,
        &acceptance.artifact.key,
        acceptance.artifact.version,
    )?;
    let doc_text = lane_doc
        .as_ref()
        .map_or("", |lane| lane.document.document.as_str());
    let evaluation = evaluate_milestone_qa_record(
        doc_text,
        pin_sha,
        report.planning_base.as_ref(),
        report.delivery.as_ref().and_then(|d| d.head.as_ref()),
    );
    apply_qa_evaluation(
        tx,
        row,
        attempt,
        pin_sha,
        task_id,
        &acceptance.artifact,
        &evaluation,
        now,
        stamp,
    )?;
    Ok(true)
}

fn fail_qa_cancelled(
    tx: &Transaction<'_>,
    row: &MilestoneRow,
    attempt: i64,
    pin_sha: Option<&str>,
    task_id: &str,
    now: i64,
    stamp: WriteAt<'_>,
) -> Result<bool, StoreError> {
    let evaluation = MilestoneQaEvaluation {
        verdict: MilestoneQaVerdict::Incomplete,
        cause: "qa_cancelled".into(),
        pin_sha: pin_sha.map(str::to_owned),
        slices: Vec::new(),
        faults: vec!["Milestone QA task was cancelled before verdict acceptance.".into()],
        next_action: Some("reopen".into()),
    };
    let next_revision = row.revision + 1;
    let eval_json = serde_json::to_string(&evaluation)?;
    tx.execute(
        "UPDATE milestone_barriers
         SET state = 'closed', verdict = 'incomplete', cause = 'qa_cancelled',
             qa_result_json = ?1, closed_at = ?2, updated_at = ?2
         WHERE project_id = ?3 AND milestone_id = ?4 AND attempt = ?5 AND state = 'running'",
        params![eval_json, now, row.project_id, row.id, attempt],
    )?;
    tx.execute(
        "UPDATE milestones
         SET status = 'qa_failed', revision = ?1, actor = ?2, updated_at = ?3
         WHERE project_id = ?4 AND id = ?5",
        params![next_revision, stamp.actor, now, row.project_id, row.id],
    )?;
    settle_milestone_wakeups(
        tx,
        &row.project_id,
        &row.id,
        Some(attempt),
        &[
            MilestoneWakeupTransition::MilestoneBarrierReady,
            MilestoneWakeupTransition::MilestoneQaReported,
        ],
        now,
    )?;
    emit_qa_failed_wakeup(
        tx,
        row,
        attempt,
        pin_sha.unwrap_or(""),
        task_id,
        None,
        &evaluation,
        now,
    )?;
    record_milestone_history(
        tx,
        &super::milestone::MilestoneHistoryMeta {
            project: &row.project_id,
            id: &row.id,
            action: "qa_failed",
            receipt_id: task_id,
            request_id: None,
            lane_key: None,
            reason: Some("qa_cancelled"),
            stamp,
        },
    )?;
    Ok(true)
}

fn read_lane_version_in_tx(
    tx: &Transaction<'_>,
    project: &str,
    key: &str,
    version: u64,
) -> Result<Option<Lane>, StoreError> {
    if let Some(lane) =
        read::<Lane>(tx, LaneRecord, project, key)?.filter(|lane| lane.version == version)
    {
        return Ok(Some(lane));
    }
    let Ok(version) = i64::try_from(version) else {
        return Ok(None);
    };
    Ok(tx
        .query_row(
            "SELECT snapshot FROM planning_history
             WHERE project = ?1 AND kind = 'lane' AND id = ?2 AND json_extract(snapshot, '$.version') = ?3
             ORDER BY sequence DESC LIMIT 1",
            params![project, key, version],
            |row| super::decode(row, 0),
        )
        .optional()?)
}

#[expect(
    clippy::too_many_arguments,
    reason = "verdict acceptance updates barrier, milestone, memberships, and wakeups together"
)]
fn apply_qa_evaluation(
    tx: &Transaction<'_>,
    row: &MilestoneRow,
    attempt: i64,
    pin_sha: &str,
    task_id: &str,
    artifact: &ReportArtifact,
    evaluation: &MilestoneQaEvaluation,
    now: i64,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    let artifact_json = serde_json::to_string(artifact)?;
    let eval_json = serde_json::to_string(evaluation)?;
    let next_revision = row.revision + 1;
    settle_milestone_wakeups(
        tx,
        &row.project_id,
        &row.id,
        Some(attempt),
        &[
            MilestoneWakeupTransition::MilestoneBarrierReady,
            MilestoneWakeupTransition::MilestoneQaReported,
        ],
        now,
    )?;

    if evaluation.verdict == MilestoneQaVerdict::Pass {
        match row.target_kind {
            MilestoneTargetKind::MilestoneQa => settle_qa_passed(
                tx,
                row,
                attempt,
                task_id,
                artifact,
                &artifact_json,
                &eval_json,
                next_revision,
                now,
                stamp,
            )?,
            MilestoneTargetKind::Release => advance_release_readiness(
                tx,
                row,
                attempt,
                task_id,
                artifact,
                &artifact_json,
                &eval_json,
                next_revision,
                now,
                stamp,
            )?,
            MilestoneTargetKind::Checkpoint => {}
        }
    } else {
        record_qa_failed(
            tx,
            row,
            attempt,
            pin_sha,
            task_id,
            artifact,
            &artifact_json,
            &eval_json,
            evaluation,
            next_revision,
            now,
            stamp,
        )?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "QA pass settlement updates barrier, memberships, milestone, wakeup, and history"
)]
fn settle_qa_passed(
    tx: &Transaction<'_>,
    row: &MilestoneRow,
    attempt: i64,
    task_id: &str,
    artifact: &ReportArtifact,
    artifact_json: &str,
    eval_json: &str,
    next_revision: i64,
    now: i64,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE milestone_barriers
         SET state = 'closed', verdict = 'pass', verdict_artifact = ?1,
             qa_result_json = ?2, cause = 'passed', closed_at = ?3, updated_at = ?3
         WHERE project_id = ?4 AND milestone_id = ?5 AND attempt = ?6 AND state = 'running'",
        params![
            artifact_json,
            eval_json,
            now,
            row.project_id,
            row.id,
            attempt
        ],
    )?;
    tx.execute(
        "UPDATE milestone_lanes
         SET state = 'ended', ended_at = ?1, ended_reason = 'settled',
             ended_by = ?2, reason = 'Milestone QA passed'
         WHERE project_id = ?3 AND milestone_id = ?4 AND state = 'active'",
        params![now, stamp.actor, row.project_id, row.id],
    )?;
    tx.execute(
        "UPDATE milestones
         SET status = 'settled', outcome = 'passed', settled_at = ?1,
             revision = ?2, actor = ?3, updated_at = ?1
         WHERE project_id = ?4 AND id = ?5",
        params![now, next_revision, stamp.actor, row.project_id, row.id],
    )?;
    settle_milestone_wakeups(
        tx,
        &row.project_id,
        &row.id,
        None,
        &[
            MilestoneWakeupTransition::MilestoneQaFailed,
            MilestoneWakeupTransition::MilestoneAttemptRetired,
            MilestoneWakeupTransition::MilestoneRedirected,
            MilestoneWakeupTransition::MilestoneCheckinRaised,
        ],
        now,
    )?;
    emit_settled_wakeup(
        tx,
        &row.project_id,
        &row.id,
        attempt,
        next_revision,
        MilestoneOutcome::Passed,
        "Milestone QA passed",
        None,
        stamp.actor,
        now,
    )?;
    record_milestone_history(
        tx,
        &super::milestone::MilestoneHistoryMeta {
            project: &row.project_id,
            id: &row.id,
            action: "qa_passed",
            receipt_id: task_id,
            request_id: None,
            lane_key: Some(&artifact.key),
            reason: Some("Milestone QA passed"),
            stamp,
        },
    )?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "release readiness transition updates barrier, milestone, wakeup, and history"
)]
fn advance_release_readiness(
    tx: &Transaction<'_>,
    row: &MilestoneRow,
    attempt: i64,
    task_id: &str,
    artifact: &ReportArtifact,
    artifact_json: &str,
    eval_json: &str,
    next_revision: i64,
    now: i64,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE milestone_barriers
         SET phase = 'check_in', verdict = 'pass', verdict_artifact = ?1,
             qa_result_json = ?2, cause = 'qa_passed', updated_at = ?3
         WHERE project_id = ?4 AND milestone_id = ?5 AND attempt = ?6 AND state = 'running'",
        params![
            artifact_json,
            eval_json,
            now,
            row.project_id,
            row.id,
            attempt
        ],
    )?;
    tx.execute(
        "UPDATE milestones
         SET status = 'check_in', revision = ?1, actor = ?2, updated_at = ?3
         WHERE project_id = ?4 AND id = ?5",
        params![next_revision, stamp.actor, now, row.project_id, row.id],
    )?;
    ensure_release_readiness_wakeup(tx, row, attempt, now)?;
    record_milestone_history(
        tx,
        &super::milestone::MilestoneHistoryMeta {
            project: &row.project_id,
            id: &row.id,
            action: "release_readiness",
            receipt_id: task_id,
            request_id: None,
            lane_key: Some(&artifact.key),
            reason: Some(
                "Milestone QA passed; waiting for operator Release Readiness conversation",
            ),
            stamp,
        },
    )?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "QA failure updates barrier, milestone, failure wakeup, and history"
)]
fn record_qa_failed(
    tx: &Transaction<'_>,
    row: &MilestoneRow,
    attempt: i64,
    pin_sha: &str,
    task_id: &str,
    artifact: &ReportArtifact,
    artifact_json: &str,
    eval_json: &str,
    evaluation: &MilestoneQaEvaluation,
    next_revision: i64,
    now: i64,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    let verdict_str = match evaluation.verdict {
        MilestoneQaVerdict::Fail => "fail",
        MilestoneQaVerdict::Incomplete => "incomplete",
        MilestoneQaVerdict::Pass => unreachable!(),
    };
    tx.execute(
        "UPDATE milestone_barriers
         SET state = 'closed', verdict = ?1, verdict_artifact = ?2,
             qa_result_json = ?3, cause = ?4, closed_at = ?5, updated_at = ?5
         WHERE project_id = ?6 AND milestone_id = ?7 AND attempt = ?8 AND state = 'running'",
        params![
            verdict_str,
            artifact_json,
            eval_json,
            evaluation.cause,
            now,
            row.project_id,
            row.id,
            attempt
        ],
    )?;
    tx.execute(
        "UPDATE milestones
         SET status = 'qa_failed', revision = ?1, actor = ?2, updated_at = ?3
         WHERE project_id = ?4 AND id = ?5",
        params![next_revision, stamp.actor, now, row.project_id, row.id],
    )?;
    emit_qa_failed_wakeup(
        tx,
        row,
        attempt,
        pin_sha,
        task_id,
        Some(artifact),
        evaluation,
        now,
    )?;
    record_milestone_history(
        tx,
        &super::milestone::MilestoneHistoryMeta {
            project: &row.project_id,
            id: &row.id,
            action: "qa_failed",
            receipt_id: task_id,
            request_id: None,
            lane_key: Some(&artifact.key),
            reason: Some(&evaluation.cause),
            stamp,
        },
    )?;
    Ok(())
}

fn ensure_release_readiness_wakeup(
    tx: &Transaction<'_>,
    row: &MilestoneRow,
    attempt: i64,
    now: i64,
) -> Result<bool, StoreError> {
    let (pin_sha, qa_task_id, verdict_artifact): (Option<String>, Option<String>, Option<String>) =
        tx.query_row(
            "SELECT pin_sha, qa_task_id, verdict_artifact
             FROM milestone_barriers
             WHERE project_id = ?1 AND milestone_id = ?2 AND attempt = ?3",
            params![row.project_id, row.id, attempt],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
    let artifact_val: Value = verdict_artifact
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or(Value::Null);
    let members = member_summaries(tx, &row.project_id, &row.id)?;
    let open_papercuts = open_papercuts_summary(tx, &row.project_id)?;
    let next_lanes = next_horizon_lanes_summary(tx, &row.project_id)?;
    let current_rev =
        read_milestone_row(tx, &row.project_id, &row.id)?.map_or(row.revision, |m| m.revision);
    let pin_display = pin_sha.as_deref().unwrap_or("<unpinned>");
    let payload = json!({
        "milestoneId": row.id,
        "milestoneTitle": row.title,
        "targetKind": "release",
        "attempt": attempt,
        "phase": "check_in",
        "waitingFor": "operator_conversation",
        "revision": current_rev,
        "pinSha": pin_sha,
        "qaTaskId": qa_task_id,
        "verdict": "pass",
        "verdictArtifact": artifact_val,
        "members": members,
        "openPapercuts": open_papercuts,
        "nextLanes": next_lanes,
        "action": "Release Readiness: Milestone QA passed. Consult the operator directly in this planner thread (no Inbox decision card is created). Explicit operator approval is required before `milestone.close` and before running any release pipeline or Effigy publish checkpoint.",
    });
    let text = format!(
        "Release Readiness for {} ({}) in project {} (attempt {}, revision {}).\n\
         Milestone QA passed at pinned SHA {}.\n\
         Hold the Release Readiness conversation directly with the operator in this planner thread (no Inbox decision card was created). Explicit operator approval is required before closing or running any release mutation.\n\
         Members: {}\nOpen papercuts: {}\nNext-horizon lanes: {}\n\n\
         After explicit operator approval, run `nucleus milestone.close {} {} {} --outcome release_approved|held|redirected --reason \"...\"`.",
        row.title,
        row.id,
        row.project_id,
        attempt,
        current_rev,
        pin_display,
        payload["members"],
        payload["openPapercuts"],
        payload["nextLanes"],
        row.project_id,
        row.id,
        current_rev,
    );
    record_milestone_wakeup(
        tx,
        &MilestoneWakeupDraft {
            project: &row.project_id,
            milestone_id: &row.id,
            attempt,
            transition: MilestoneWakeupTransition::MilestoneCheckinRaised,
            cause_key: "release_readiness",
            payload: &payload,
            notice_text: &text,
            now,
        },
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "failure wakeup records full QA evidence payload and planner repair instructions"
)]
fn emit_qa_failed_wakeup(
    tx: &Transaction<'_>,
    row: &MilestoneRow,
    attempt: i64,
    pin_sha: &str,
    qa_task_id: &str,
    artifact: Option<&ReportArtifact>,
    evaluation: &MilestoneQaEvaluation,
    now: i64,
) -> Result<bool, StoreError> {
    let next_action = evaluation.next_action.as_deref().unwrap_or("reopen");
    let action = if next_action == "file_repairs" {
        "Inspect the failing QA slices, file repair leads for proven regressions at the pinned SHA, reopen the milestone to draft, complete repair lanes, and re-activate."
    } else {
        "Inspect the incomplete/faulted QA evidence, consult the operator, reopen the milestone to draft, and re-activate when ready."
    };
    let current_rev =
        read_milestone_row(tx, &row.project_id, &row.id)?.map_or(row.revision, |m| m.revision);
    let payload = json!({
        "milestoneId": row.id,
        "milestoneTitle": row.title,
        "attempt": attempt,
        "revision": current_rev,
        "pinSha": pin_sha,
        "qaTaskId": qa_task_id,
        "verdict": evaluation.verdict,
        "cause": evaluation.cause,
        "artifact": artifact,
        "slices": evaluation.slices,
        "faults": evaluation.faults,
        "nextAction": next_action,
        "action": action,
    });
    let text = format!(
        "Milestone QA failed for {} ({}) in project {} (attempt {}, pin {}, verdict {:?}, cause {}).\n\
         Next action: `{}`.\n\
         {}\n\
         Slices: {}\nFaults: {}\n\n\
         Inspect with `nucleus milestone.get {} {}`, then `nucleus milestone.reopen {} {} {} --reason \"...\"`.",
        row.title,
        row.id,
        row.project_id,
        attempt,
        pin_sha,
        evaluation.verdict,
        evaluation.cause,
        next_action,
        action,
        payload["slices"],
        payload["faults"],
        row.project_id,
        row.id,
        row.project_id,
        row.id,
        current_rev,
    );
    record_milestone_wakeup(
        tx,
        &MilestoneWakeupDraft {
            project: &row.project_id,
            milestone_id: &row.id,
            attempt,
            transition: MilestoneWakeupTransition::MilestoneQaFailed,
            cause_key: &format!("qa_failed:{}", evaluation.cause),
            payload: &payload,
            notice_text: &text,
            now,
        },
    )
}
