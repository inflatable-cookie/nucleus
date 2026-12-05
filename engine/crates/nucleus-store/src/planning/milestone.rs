use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    Lane, LaneDisposition, LaneRecord, MAX_TEXT_BYTES, RecordKind, WriteAt, read, record_history,
    valid_key,
};
use crate::{Store, StoreError};

/// Target gate for a scope-bound milestone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneTargetKind {
    MilestoneQa,
    Release,
    Checkpoint,
}

impl MilestoneTargetKind {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::MilestoneQa => "milestone_qa",
            Self::Release => "release",
            Self::Checkpoint => "checkpoint",
        }
    }

    pub(super) fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "milestone_qa" => Ok(Self::MilestoneQa),
            "release" => Ok(Self::Release),
            "checkpoint" => Ok(Self::Checkpoint),
            _ => Err(StoreError::PlanningInput),
        }
    }
}

/// Lifecycle status of a milestone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneStatus {
    Draft,
    Open,
    Qa,
    QaFailed,
    CheckIn,
    Settled,
    Cancelled,
}

impl MilestoneStatus {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Open => "open",
            Self::Qa => "qa",
            Self::QaFailed => "qa_failed",
            Self::CheckIn => "check_in",
            Self::Settled => "settled",
            Self::Cancelled => "cancelled",
        }
    }

    fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "draft" => Ok(Self::Draft),
            "open" => Ok(Self::Open),
            "qa" => Ok(Self::Qa),
            "qa_failed" => Ok(Self::QaFailed),
            "check_in" => Ok(Self::CheckIn),
            "settled" => Ok(Self::Settled),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(StoreError::PlanningInput),
        }
    }
}

/// Terminal outcome recorded when a milestone settles or is cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneOutcome {
    Passed,
    ReleaseApproved,
    Checked,
    Held,
    Cancelled,
}

impl MilestoneOutcome {
    fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "passed" => Ok(Self::Passed),
            "release_approved" => Ok(Self::ReleaseApproved),
            "checked" => Ok(Self::Checked),
            "held" => Ok(Self::Held),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(StoreError::PlanningInput),
        }
    }
}

/// Membership state of a lane inside a milestone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneMemberState {
    Active,
    Ended,
}

impl MilestoneMemberState {
    fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "active" => Ok(Self::Active),
            "ended" => Ok(Self::Ended),
            _ => Err(StoreError::PlanningInput),
        }
    }
}

/// Reason a milestone lane membership ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneMemberEndReason {
    Removed,
    Settled,
    Cancelled,
}

impl MilestoneMemberEndReason {
    fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "removed" => Ok(Self::Removed),
            "settled" => Ok(Self::Settled),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(StoreError::PlanningInput),
        }
    }
}

/// A lane attached to a milestone, including ended audit history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MilestoneMember {
    pub lane_key: String,
    pub state: MilestoneMemberState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lane_status: Option<String>,
    pub added_revision: i64,
    pub added_by: String,
    pub added_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_reason: Option<MilestoneMemberEndReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Durable milestone record and its lane memberships, barriers, and wakeups.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Milestone {
    pub project_id: String,
    pub id: String,
    pub revision: i64,
    pub title: String,
    pub scope: String,
    pub target_kind: MilestoneTargetKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_lane_key: Option<String>,
    pub status: MilestoneStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<MilestoneOutcome>,
    pub actor: String,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_state: Option<super::milestone_barrier::MilestoneWaitingState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_barrier: Option<super::milestone_barrier::MilestoneBarrier>,
    #[serde(default)]
    pub barriers: Vec<super::milestone_barrier::MilestoneBarrier>,
    #[serde(default)]
    pub pending_wakeups: Vec<super::milestone_barrier::MilestoneWakeup>,
    pub members: Vec<MilestoneMember>,
}

/// Durable receipt returned by every committed or replayed milestone write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MilestoneWriteReceipt {
    pub receipt_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub milestone_id: String,
    pub operation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<i64>,
    pub revision: i64,
    pub actor: String,
    pub recorded_at: i64,
    pub replayed: bool,
}

/// Milestone state paired with the durable write receipt from the operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MilestoneWriteResult {
    #[serde(flatten)]
    pub milestone: Milestone,
    pub receipt: MilestoneWriteReceipt,
}

/// Fields needed to create a new draft milestone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMilestoneInput {
    #[serde(default)]
    pub id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub scope: String,
    pub target_kind: MilestoneTargetKind,
    #[serde(default)]
    pub report_lane_key: Option<String>,
    #[serde(default)]
    pub lanes: Vec<String>,
}

/// Fields replaced when editing a draft milestone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMilestoneInput {
    pub title: String,
    #[serde(default)]
    pub scope: String,
    pub target_kind: MilestoneTargetKind,
    #[serde(default)]
    pub report_lane_key: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MilestoneHistorySnapshot<'a> {
    #[serde(flatten)]
    milestone: &'a Milestone,
    receipt_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lane_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}

pub(super) struct MilestoneRow {
    pub(super) project_id: String,
    pub(super) id: String,
    pub(super) revision: i64,
    pub(super) title: String,
    pub(super) scope: String,
    pub(super) target_kind: MilestoneTargetKind,
    pub(super) report_lane_key: Option<String>,
    pub(super) status: MilestoneStatus,
    pub(super) outcome: Option<MilestoneOutcome>,
    pub(super) actor: String,
    pub(super) created_at: i64,
    pub(super) updated_at: i64,
    pub(super) settled_at: Option<i64>,
}

pub(super) fn read_milestone_row(
    db: &Connection,
    project: &str,
    id: &str,
) -> Result<Option<MilestoneRow>, StoreError> {
    db.query_row(
        "SELECT project_id, id, revision, title, scope, target_kind, report_lane_key,
                status, outcome, actor, created_at, updated_at, settled_at
         FROM milestones WHERE project_id = ?1 AND id = ?2",
        params![project, id],
        decode_milestone_row,
    )
    .optional()?
    .transpose()
}

fn decode_milestone_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<MilestoneRow, StoreError>> {
    let target_kind: String = row.get(5)?;
    let status: String = row.get(7)?;
    let outcome: Option<String> = row.get(8)?;
    Ok((|| {
        Ok(MilestoneRow {
            project_id: row.get(0)?,
            id: row.get(1)?,
            revision: row.get(2)?,
            title: row.get(3)?,
            scope: row.get(4)?,
            target_kind: MilestoneTargetKind::parse(&target_kind)?,
            report_lane_key: row.get(6)?,
            status: MilestoneStatus::parse(&status)?,
            outcome: outcome
                .as_deref()
                .map(MilestoneOutcome::parse)
                .transpose()?,
            actor: row.get(9)?,
            created_at: row.get(10)?,
            updated_at: row.get(11)?,
            settled_at: row.get(12)?,
        })
    })())
}

pub(super) fn read_members(
    db: &Connection,
    project: &str,
    milestone_id: &str,
) -> Result<Vec<MilestoneMember>, StoreError> {
    let mut query = db.prepare_cached(
        "SELECT ml.lane_key, ml.state, json_extract(pl.snapshot, '$.status'),
                ml.added_revision, ml.added_by, ml.added_at,
                ml.ended_at, ml.ended_reason, ml.ended_by, ml.reason
         FROM milestone_lanes ml
         LEFT JOIN planning_lanes pl ON pl.project = ml.project_id AND pl.id = ml.lane_key
         WHERE ml.project_id = ?1 AND ml.milestone_id = ?2
         ORDER BY ml.added_revision ASC, ml.lane_key ASC",
    )?;
    let rows = query.query_map(params![project, milestone_id], |row| {
        let state: String = row.get(1)?;
        let ended_reason: Option<String> = row.get(7)?;
        Ok((
            row.get::<_, String>(0)?,
            state,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, Option<i64>>(6)?,
            ended_reason,
            row.get::<_, Option<String>>(8)?,
            row.get::<_, Option<String>>(9)?,
        ))
    })?;
    let mut members = Vec::new();
    for row in rows {
        let (
            lane_key,
            state,
            lane_status,
            added_revision,
            added_by,
            added_at,
            ended_at,
            ended_reason,
            ended_by,
            reason,
        ) = row?;
        members.push(MilestoneMember {
            lane_key,
            state: MilestoneMemberState::parse(&state)?,
            lane_status,
            added_revision,
            added_by,
            added_at,
            ended_at,
            ended_reason: ended_reason
                .as_deref()
                .map(MilestoneMemberEndReason::parse)
                .transpose()?,
            ended_by,
            reason,
        });
    }
    Ok(members)
}

fn read_milestone(
    db: &Connection,
    project: &str,
    id: &str,
) -> Result<Option<Milestone>, StoreError> {
    let Some(row) = read_milestone_row(db, project, id)? else {
        return Ok(None);
    };
    let members = read_members(db, project, id)?;
    let barriers = super::milestone_barrier::read_barriers(db, project, id)?;
    let current_barrier = barriers
        .iter()
        .find(|barrier| barrier.state == super::milestone_barrier::MilestoneBarrierState::Running)
        .or_else(|| barriers.last())
        .cloned();
    let waiting_state =
        super::milestone_barrier::waiting_state(row.status, current_barrier.as_ref());
    let pending_wakeups = super::milestone_barrier::read_pending_wakeups(db, project, id)?;
    Ok(Some(Milestone {
        project_id: row.project_id,
        id: row.id,
        revision: row.revision,
        title: row.title,
        scope: row.scope,
        target_kind: row.target_kind,
        report_lane_key: row.report_lane_key,
        status: row.status,
        outcome: row.outcome,
        actor: row.actor,
        created_at: row.created_at,
        updated_at: row.updated_at,
        settled_at: row.settled_at,
        waiting_state,
        current_barrier,
        barriers,
        pending_wakeups,
        members,
    }))
}

fn validate_milestone_fields(
    tx: &Transaction<'_>,
    project: &str,
    title: &str,
    scope: &str,
    target_kind: MilestoneTargetKind,
    report_lane_key: Option<&str>,
) -> Result<(), StoreError> {
    if title.trim().is_empty() || title.len() > MAX_TEXT_BYTES || scope.len() > MAX_TEXT_BYTES {
        return Err(StoreError::PlanningInput);
    }
    match (target_kind, report_lane_key) {
        (MilestoneTargetKind::Checkpoint, None) => Ok(()),
        (MilestoneTargetKind::MilestoneQa | MilestoneTargetKind::Release, Some(lane_key))
            if valid_key(lane_key)
                && read::<Lane>(tx, LaneRecord, project, lane_key)?.is_some() =>
        {
            Ok(())
        }
        _ => Err(StoreError::PlanningInput),
    }
}

fn check_lane_joinable(
    tx: &Transaction<'_>,
    project: &str,
    lane_key: &str,
) -> Result<(), StoreError> {
    if !valid_key(lane_key) {
        return Err(StoreError::PlanningInput);
    }
    let lane = read::<Lane>(tx, LaneRecord, project, lane_key)?.ok_or(StoreError::PlanningInput)?;
    if matches!(lane.disposition, LaneDisposition::Dropped { .. }) {
        return Err(StoreError::MilestoneRule(
            "dropped lane cannot join a milestone",
        ));
    }
    let owner: Option<String> = tx
        .query_row(
            "SELECT milestone_id FROM milestone_lanes
             WHERE project_id = ?1 AND lane_key = ?2 AND state = 'active'",
            params![project, lane_key],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(milestone) = owner {
        return Err(StoreError::MilestoneMembershipConflict {
            lane: lane_key.to_owned(),
            milestone,
        });
    }
    Ok(())
}

pub(super) fn check_milestone_revision(
    tx: &Transaction<'_>,
    project: &str,
    id: &str,
    expected_revision: i64,
) -> Result<MilestoneRow, StoreError> {
    let row = read_milestone_row(tx, project, id)?.ok_or(StoreError::PlanningMissing)?;
    if row.revision != expected_revision {
        return Err(StoreError::MilestoneConflict {
            current: row.revision,
        });
    }
    Ok(row)
}

fn require_draft(row: &MilestoneRow) -> Result<(), StoreError> {
    if row.status != MilestoneStatus::Draft {
        return Err(StoreError::MilestoneStateConflict {
            status: row.status.as_str().to_owned(),
            current: row.revision,
        });
    }
    Ok(())
}

pub(super) struct MilestoneHistoryMeta<'a> {
    pub(super) project: &'a str,
    pub(super) id: &'a str,
    pub(super) action: &'a str,
    pub(super) receipt_id: &'a str,
    pub(super) request_id: Option<&'a str>,
    pub(super) lane_key: Option<&'a str>,
    pub(super) reason: Option<&'a str>,
    pub(super) stamp: WriteAt<'a>,
}

pub(super) fn record_milestone_history(
    tx: &Transaction<'_>,
    meta: &MilestoneHistoryMeta<'_>,
) -> Result<Milestone, StoreError> {
    let milestone =
        read_milestone(tx, meta.project, meta.id)?.ok_or(StoreError::PlanningMissing)?;
    let snapshot = serde_json::to_string(&MilestoneHistorySnapshot {
        milestone: &milestone,
        receipt_id: meta.receipt_id,
        request_id: meta.request_id,
        lane_key: meta.lane_key,
        reason: meta.reason,
    })?;
    record_history(
        tx,
        RecordKind::Milestone,
        meta.project,
        meta.id,
        meta.action,
        &snapshot,
        meta.stamp,
    )?;
    Ok(milestone)
}

pub(super) fn validate_request_id(request_id: Option<&str>) -> Result<Option<&str>, StoreError> {
    match request_id {
        None => Ok(None),
        Some(value)
            if !value.is_empty()
                && value == value.trim()
                && value.len() <= 256
                && !value.bytes().any(|byte| byte.is_ascii_control()) =>
        {
            Ok(Some(value))
        }
        Some(_) => Err(StoreError::PlanningInput),
    }
}

pub(super) fn hash_request_digest<T: Serialize>(payload: &T) -> Result<String, StoreError> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(payload)?)))
}

fn new_milestone_id(prefix: &str) -> Result<String, StoreError> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| StoreError::PlanningConflict)?;
    Ok(format!("{prefix}-{}", hex::encode(bytes)))
}

struct ExpectedReceiptMatch<'a> {
    request_id: Option<&'a str>,
    recovery_key: Option<&'a str>,
    operation: &'a str,
    milestone_id: Option<&'a str>,
    expected_revision: Option<i64>,
    request_digest: &'a str,
    actor: &'a str,
}

fn unkeyed_recovery_key(
    project: &str,
    actor: &str,
    operation: &str,
    milestone_id: Option<&str>,
    expected_revision: Option<i64>,
    request_digest: &str,
) -> Result<String, StoreError> {
    hash_request_digest(&(
        "auto",
        project,
        actor,
        operation,
        milestone_id,
        expected_revision,
        request_digest,
    ))
}

type StoredReceiptRow = (
    String,
    String,
    String,
    Option<i64>,
    i64,
    String,
    String,
    i64,
    String,
);

fn decode_receipt_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredReceiptRow> {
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
    ))
}

fn lookup_replay_receipt(
    tx: &Transaction<'_>,
    project: &str,
    expected: &ExpectedReceiptMatch<'_>,
) -> Result<Option<MilestoneWriteResult>, StoreError> {
    let row = match (expected.request_id, expected.recovery_key) {
        (Some(req_id), _) => tx
            .query_row(
                "SELECT receipt_id, operation, milestone_id, expected_revision, resulting_revision,
                        request_digest, actor, recorded_at, response_json
                 FROM milestone_write_receipts
                 WHERE project_id = ?1 AND request_id = ?2",
                params![project, req_id],
                decode_receipt_row,
            )
            .optional()?,
        (None, Some(recovery_key)) => tx
            .query_row(
                "SELECT receipt_id, operation, milestone_id, expected_revision, resulting_revision,
                        request_digest, actor, recorded_at, response_json
                 FROM milestone_write_receipts
                 WHERE project_id = ?1 AND recovery_key = ?2 AND request_id IS NULL
                 ORDER BY rowid DESC
                 LIMIT 1",
                params![project, recovery_key],
                decode_receipt_row,
            )
            .optional()?,
        (None, None) => None,
    };
    let Some((
        receipt_id,
        operation,
        milestone_id,
        expected_revision,
        revision,
        request_digest,
        actor,
        recorded_at,
        response_json,
    )) = row
    else {
        return Ok(None);
    };
    let milestone_matches = expected
        .milestone_id
        .is_none_or(|target| target == milestone_id);
    let actor_matches = expected.request_id.is_some() || actor == expected.actor;
    if operation != expected.operation
        || !milestone_matches
        || expected_revision != expected.expected_revision
        || request_digest != expected.request_digest
        || !actor_matches
    {
        if expected.request_id.is_some() {
            return Err(StoreError::MilestoneRule(
                "requestId was already used for a different milestone write",
            ));
        }
        return Ok(None);
    }
    let milestone: Milestone = serde_json::from_str(&response_json)?;
    Ok(Some(MilestoneWriteResult {
        milestone,
        receipt: MilestoneWriteReceipt {
            receipt_id,
            request_id: expected.request_id.map(str::to_owned),
            milestone_id,
            operation,
            expected_revision,
            revision,
            actor,
            recorded_at,
            replayed: true,
        },
    }))
}

pub(super) struct RevisionWriteSpec<'a> {
    pub(super) project: &'a str,
    pub(super) milestone_id: &'a str,
    pub(super) expected_revision: i64,
    pub(super) operation: &'a str,
    pub(super) request_id: Option<&'a str>,
    pub(super) request_digest: &'a str,
    pub(super) stamp: WriteAt<'a>,
}

pub(super) enum PreparedRevisionWrite {
    Replayed(Box<MilestoneWriteResult>),
    Ready {
        row: Box<MilestoneRow>,
        at_ms: i64,
        next_revision: i64,
        recovery_key: Option<String>,
    },
}

pub(super) fn prepare_revision_write(
    tx: &Transaction<'_>,
    spec: &RevisionWriteSpec<'_>,
) -> Result<PreparedRevisionWrite, StoreError> {
    let at_ms = i64::try_from(spec.stamp.at_ms).map_err(|_| StoreError::PlanningInput)?;
    let recovery_key = spec
        .request_id
        .is_none()
        .then(|| {
            unkeyed_recovery_key(
                spec.project,
                spec.stamp.actor,
                spec.operation,
                Some(spec.milestone_id),
                Some(spec.expected_revision),
                spec.request_digest,
            )
        })
        .transpose()?;
    if let Some(replayed) = lookup_replay_receipt(
        tx,
        spec.project,
        &ExpectedReceiptMatch {
            request_id: spec.request_id,
            recovery_key: recovery_key.as_deref(),
            operation: spec.operation,
            milestone_id: Some(spec.milestone_id),
            expected_revision: Some(spec.expected_revision),
            request_digest: spec.request_digest,
            actor: spec.stamp.actor,
        },
    )? {
        return Ok(PreparedRevisionWrite::Replayed(Box::new(replayed)));
    }
    let row =
        check_milestone_revision(tx, spec.project, spec.milestone_id, spec.expected_revision)?;
    let next_revision = row
        .revision
        .checked_add(1)
        .ok_or(StoreError::PlanningConflict)?;
    Ok(PreparedRevisionWrite::Ready {
        row: Box::new(row),
        at_ms,
        next_revision,
        recovery_key,
    })
}

fn validate_initial_lanes(
    tx: &Transaction<'_>,
    project: &str,
    lanes: &[String],
) -> Result<(), StoreError> {
    let mut seen = BTreeSet::new();
    for lane_key in lanes {
        if !seen.insert(lane_key.as_str()) {
            return Err(StoreError::PlanningInput);
        }
        check_lane_joinable(tx, project, lane_key)?;
    }
    Ok(())
}

fn insert_initial_lanes(
    tx: &Transaction<'_>,
    project: &str,
    milestone_id: &str,
    lanes: &[String],
    actor: &str,
    at_ms: i64,
) -> Result<(), StoreError> {
    for lane_key in lanes {
        tx.execute(
            "INSERT INTO milestone_lanes (
                project_id, milestone_id, lane_key, state, added_revision, added_by, added_at,
                ended_at, ended_reason, ended_by, reason
             ) VALUES (?1, ?2, ?3, 'active', 1, ?4, ?5, NULL, NULL, NULL, NULL)",
            params![project, milestone_id, lane_key, actor, at_ms],
        )?;
    }
    Ok(())
}

pub(super) struct ReceiptInsert<'a> {
    pub(super) project: &'a str,
    pub(super) request_id: Option<&'a str>,
    pub(super) recovery_key: Option<&'a str>,
    pub(super) operation: &'a str,
    pub(super) milestone_id: &'a str,
    pub(super) expected_revision: Option<i64>,
    pub(super) request_digest: &'a str,
    pub(super) lane_key: Option<&'a str>,
    pub(super) reason: Option<&'a str>,
    pub(super) stamp: WriteAt<'a>,
}

pub(super) fn finish_milestone_write(
    tx: &Transaction<'_>,
    meta: &ReceiptInsert<'_>,
) -> Result<MilestoneWriteResult, StoreError> {
    let at_ms = i64::try_from(meta.stamp.at_ms).map_err(|_| StoreError::PlanningInput)?;
    let receipt_id = new_milestone_id("msrec")?;
    let milestone = record_milestone_history(
        tx,
        &MilestoneHistoryMeta {
            project: meta.project,
            id: meta.milestone_id,
            action: meta.operation,
            receipt_id: &receipt_id,
            request_id: meta.request_id,
            lane_key: meta.lane_key,
            reason: meta.reason,
            stamp: meta.stamp,
        },
    )?;
    let response_json = serde_json::to_string(&milestone)?;
    tx.execute(
        "INSERT INTO milestone_write_receipts (
            project_id, receipt_id, request_id, recovery_key, operation, milestone_id,
            expected_revision, resulting_revision, request_digest, actor, recorded_at, response_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            meta.project,
            receipt_id,
            meta.request_id,
            meta.recovery_key,
            meta.operation,
            meta.milestone_id,
            meta.expected_revision,
            milestone.revision,
            meta.request_digest,
            meta.stamp.actor,
            at_ms,
            response_json,
        ],
    )?;
    Ok(MilestoneWriteResult {
        receipt: MilestoneWriteReceipt {
            receipt_id,
            request_id: meta.request_id.map(str::to_owned),
            milestone_id: milestone.id.clone(),
            operation: meta.operation.to_owned(),
            expected_revision: meta.expected_revision,
            revision: milestone.revision,
            actor: meta.stamp.actor.to_owned(),
            recorded_at: at_ms,
            replayed: false,
        },
        milestone,
    })
}

impl Store {
    /// Read one milestone and its memberships by project and ID.
    ///
    /// # Errors
    /// Returns an error if the milestone tables cannot be read.
    pub fn milestone(&self, project: &str, id: &str) -> Result<Option<Milestone>, StoreError> {
        read_milestone(&self.connection, project, id)
    }

    /// List all milestones for a project, ordered by creation time then ID.
    ///
    /// # Errors
    /// Returns an error if the milestone tables cannot be read.
    pub fn milestones(&self, project: &str) -> Result<Vec<Milestone>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT id FROM milestones WHERE project_id = ?1 ORDER BY created_at ASC, id ASC",
        )?;
        let ids = query
            .query_map([project], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        ids.into_iter()
            .filter_map(|id| read_milestone(&self.connection, project, &id).transpose())
            .collect()
    }

    /// Create a new milestone in `draft` status, optionally attaching initial lanes.
    ///
    /// A caller-known `request_id` is required before committing so repeated creates reliably
    /// return the recorded milestone and receipt (including after terminal transitions) without
    /// confusing distinct identical creates.
    ///
    /// # Errors
    /// Returns an error if `request_id` is omitted or invalid, input validation fails,
    /// `request_id` was reused with different arguments, the milestone ID already exists,
    /// or any initial lane violates membership rules.
    pub fn create_milestone(
        &mut self,
        project: &str,
        input: &CreateMilestoneInput,
        request_id: Option<&str>,
        stamp: WriteAt<'_>,
    ) -> Result<MilestoneWriteResult, StoreError> {
        let request_id = Some(validate_request_id(request_id)?.ok_or(
            StoreError::MilestoneInput("milestone create requires requestId"),
        )?);
        let at_ms = i64::try_from(stamp.at_ms).map_err(|_| StoreError::PlanningInput)?;
        if let Some(id) = input.id.as_deref()
            && !valid_key(id)
        {
            return Err(StoreError::PlanningInput);
        }
        let request_digest = hash_request_digest(&(
            "create",
            &input.id,
            &input.title,
            &input.scope,
            input.target_kind.as_str(),
            &input.report_lane_key,
            &input.lanes,
        ))?;
        let tx = self.write_transaction()?;
        if let Some(replayed) = lookup_replay_receipt(
            &tx,
            project,
            &ExpectedReceiptMatch {
                request_id,
                recovery_key: None,
                operation: "create",
                milestone_id: input.id.as_deref(),
                expected_revision: None,
                request_digest: &request_digest,
                actor: stamp.actor,
            },
        )? {
            return Ok(replayed);
        }
        validate_milestone_fields(
            &tx,
            project,
            &input.title,
            &input.scope,
            input.target_kind,
            input.report_lane_key.as_deref(),
        )?;
        validate_initial_lanes(&tx, project, &input.lanes)?;
        let id = match &input.id {
            Some(id) => id.clone(),
            None => new_milestone_id("ms")?,
        };
        let inserted = tx.execute(
            "INSERT INTO milestones (
                project_id, id, revision, title, scope, target_kind, report_lane_key,
                status, outcome, actor, created_at, updated_at, settled_at
             ) VALUES (?1, ?2, 1, ?3, ?4, ?5, ?6, 'draft', NULL, ?7, ?8, ?8, NULL)
             ON CONFLICT(project_id, id) DO NOTHING",
            params![
                project,
                id,
                input.title,
                input.scope,
                input.target_kind.as_str(),
                input.report_lane_key,
                stamp.actor,
                at_ms,
            ],
        )?;
        if inserted == 0 {
            return Err(StoreError::PlanningConflict);
        }
        insert_initial_lanes(&tx, project, &id, &input.lanes, stamp.actor, at_ms)?;
        let result = finish_milestone_write(
            &tx,
            &ReceiptInsert {
                project,
                request_id,
                recovery_key: None,
                operation: "create",
                milestone_id: &id,
                expected_revision: None,
                request_digest: &request_digest,
                lane_key: None,
                reason: Some("Milestone created"),
                stamp,
            },
        )?;
        tx.commit()?;
        Ok(result)
    }

    /// Replace a draft milestone's editable fields under an exact revision fence.
    ///
    /// # Errors
    /// Returns an error if the milestone is missing, revision is stale (unless replaying a
    /// matching write receipt), status is not `draft`, or input validation fails.
    pub fn update_milestone(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        input: &UpdateMilestoneInput,
        request_id: Option<&str>,
        stamp: WriteAt<'_>,
    ) -> Result<MilestoneWriteResult, StoreError> {
        let request_id = validate_request_id(request_id)?;
        let request_digest = hash_request_digest(&(
            "edit",
            id,
            expected_revision,
            &input.title,
            &input.scope,
            input.target_kind.as_str(),
            &input.report_lane_key,
            &input.reason,
        ))?;
        let tx = self.write_transaction()?;
        let (row, at_ms, next_revision, recovery_key) = match prepare_revision_write(
            &tx,
            &RevisionWriteSpec {
                project,
                milestone_id: id,
                expected_revision,
                operation: "edit",
                request_id,
                request_digest: &request_digest,
                stamp,
            },
        )? {
            PreparedRevisionWrite::Replayed(replayed) => return Ok(*replayed),
            PreparedRevisionWrite::Ready {
                row,
                at_ms,
                next_revision,
                recovery_key,
            } => (row, at_ms, next_revision, recovery_key),
        };
        require_draft(&row)?;
        validate_milestone_fields(
            &tx,
            project,
            &input.title,
            &input.scope,
            input.target_kind,
            input.report_lane_key.as_deref(),
        )?;
        if let Some(reason) = input.reason.as_deref()
            && (reason.trim().is_empty() || reason.len() > MAX_TEXT_BYTES)
        {
            return Err(StoreError::PlanningInput);
        }
        tx.execute(
            "UPDATE milestones
             SET revision = ?1, title = ?2, scope = ?3, target_kind = ?4, report_lane_key = ?5,
                 actor = ?6, updated_at = ?7
             WHERE project_id = ?8 AND id = ?9",
            params![
                next_revision,
                input.title,
                input.scope,
                input.target_kind.as_str(),
                input.report_lane_key,
                stamp.actor,
                at_ms,
                project,
                id,
            ],
        )?;
        let reason = input.reason.as_deref().unwrap_or("Milestone updated");
        let result = finish_milestone_write(
            &tx,
            &ReceiptInsert {
                project,
                request_id,
                recovery_key: recovery_key.as_deref(),
                operation: "edit",
                milestone_id: id,
                expected_revision: Some(expected_revision),
                request_digest: &request_digest,
                lane_key: None,
                reason: Some(reason),
                stamp,
            },
        )?;
        tx.commit()?;
        Ok(result)
    }

    /// Attach a lane to a draft milestone under an exact revision fence.
    ///
    /// # Errors
    /// Returns an error if the milestone is missing, revision is stale (unless replaying a
    /// matching write receipt), status is not `draft`, the lane is missing or dropped, or the
    /// lane is already active in a milestone.
    pub fn attach_milestone_lane(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        lane_key: &str,
        request_id: Option<&str>,
        stamp: WriteAt<'_>,
    ) -> Result<MilestoneWriteResult, StoreError> {
        let request_id = validate_request_id(request_id)?;
        let request_digest = hash_request_digest(&("lane_add", id, expected_revision, lane_key))?;
        let tx = self.write_transaction()?;
        let (row, at_ms, next_revision, recovery_key) = match prepare_revision_write(
            &tx,
            &RevisionWriteSpec {
                project,
                milestone_id: id,
                expected_revision,
                operation: "lane_add",
                request_id,
                request_digest: &request_digest,
                stamp,
            },
        )? {
            PreparedRevisionWrite::Replayed(replayed) => return Ok(*replayed),
            PreparedRevisionWrite::Ready {
                row,
                at_ms,
                next_revision,
                recovery_key,
            } => (row, at_ms, next_revision, recovery_key),
        };
        require_draft(&row)?;
        check_lane_joinable(&tx, project, lane_key)?;
        tx.execute(
            "INSERT INTO milestone_lanes (
                project_id, milestone_id, lane_key, state, added_revision, added_by, added_at,
                ended_at, ended_reason, ended_by, reason
             ) VALUES (?1, ?2, ?3, 'active', ?4, ?5, ?6, NULL, NULL, NULL, NULL)",
            params![project, id, lane_key, next_revision, stamp.actor, at_ms],
        )?;
        tx.execute(
            "UPDATE milestones SET revision = ?1, actor = ?2, updated_at = ?3
             WHERE project_id = ?4 AND id = ?5",
            params![next_revision, stamp.actor, at_ms, project, id],
        )?;
        let result = finish_milestone_write(
            &tx,
            &ReceiptInsert {
                project,
                request_id,
                recovery_key: recovery_key.as_deref(),
                operation: "lane_add",
                milestone_id: id,
                expected_revision: Some(expected_revision),
                request_digest: &request_digest,
                lane_key: Some(lane_key),
                reason: Some("Lane attached"),
                stamp,
            },
        )?;
        tx.commit()?;
        Ok(result)
    }

    /// Detach an active lane from a draft milestone with a required reason.
    ///
    /// # Errors
    /// Returns an error if the milestone is missing, revision is stale (unless replaying a
    /// matching write receipt), status is not `draft`, the reason is blank, or the lane is
    /// not active in this milestone.
    #[expect(
        clippy::too_many_arguments,
        reason = "lane detachment carries expected revision, lane, reason, and request identity"
    )]
    pub fn detach_milestone_lane(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        lane_key: &str,
        reason: &str,
        request_id: Option<&str>,
        stamp: WriteAt<'_>,
    ) -> Result<MilestoneWriteResult, StoreError> {
        let request_id = validate_request_id(request_id)?;
        let request_digest =
            hash_request_digest(&("lane_remove", id, expected_revision, lane_key, reason))?;
        let tx = self.write_transaction()?;
        let (row, at_ms, next_revision, recovery_key) = match prepare_revision_write(
            &tx,
            &RevisionWriteSpec {
                project,
                milestone_id: id,
                expected_revision,
                operation: "lane_remove",
                request_id,
                request_digest: &request_digest,
                stamp,
            },
        )? {
            PreparedRevisionWrite::Replayed(replayed) => return Ok(*replayed),
            PreparedRevisionWrite::Ready {
                row,
                at_ms,
                next_revision,
                recovery_key,
            } => (row, at_ms, next_revision, recovery_key),
        };
        require_draft(&row)?;
        if reason.trim().is_empty() || reason.len() > MAX_TEXT_BYTES || !valid_key(lane_key) {
            return Err(StoreError::PlanningInput);
        }
        let updated = tx.execute(
            "UPDATE milestone_lanes
             SET state = 'ended', ended_at = ?1, ended_reason = 'removed', ended_by = ?2, reason = ?3
             WHERE project_id = ?4 AND milestone_id = ?5 AND lane_key = ?6 AND state = 'active'",
            params![at_ms, stamp.actor, reason, project, id, lane_key],
        )?;
        if updated == 0 {
            return Err(StoreError::MilestoneRule(
                "lane is not an active member of this milestone",
            ));
        }
        tx.execute(
            "UPDATE milestones SET revision = ?1, actor = ?2, updated_at = ?3
             WHERE project_id = ?4 AND id = ?5",
            params![next_revision, stamp.actor, at_ms, project, id],
        )?;
        let result = finish_milestone_write(
            &tx,
            &ReceiptInsert {
                project,
                request_id,
                recovery_key: recovery_key.as_deref(),
                operation: "lane_remove",
                milestone_id: id,
                expected_revision: Some(expected_revision),
                request_digest: &request_digest,
                lane_key: Some(lane_key),
                reason: Some(reason),
                stamp,
            },
        )?;
        tx.commit()?;
        Ok(result)
    }

    /// Activate a draft milestone into `open` status when it has at least one active member.
    ///
    /// # Errors
    /// Returns an error if the milestone is missing, revision is stale (unless replaying a
    /// matching write receipt), status is not `draft`, or the milestone has no active members.
    pub fn activate_milestone(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        request_id: Option<&str>,
        stamp: WriteAt<'_>,
    ) -> Result<MilestoneWriteResult, StoreError> {
        let request_id = validate_request_id(request_id)?;
        let request_digest = hash_request_digest(&("activate", id, expected_revision))?;
        let tx = self.write_transaction()?;
        let (row, at_ms, next_revision, recovery_key) = match prepare_revision_write(
            &tx,
            &RevisionWriteSpec {
                project,
                milestone_id: id,
                expected_revision,
                operation: "activate",
                request_id,
                request_digest: &request_digest,
                stamp,
            },
        )? {
            PreparedRevisionWrite::Replayed(replayed) => return Ok(*replayed),
            PreparedRevisionWrite::Ready {
                row,
                at_ms,
                next_revision,
                recovery_key,
            } => (row, at_ms, next_revision, recovery_key),
        };
        require_draft(&row)?;
        let active_count: i64 = tx.query_row(
            "SELECT count(*) FROM milestone_lanes
             WHERE project_id = ?1 AND milestone_id = ?2 AND state = 'active'",
            params![project, id],
            |r| r.get(0),
        )?;
        if active_count == 0 {
            return Err(StoreError::MilestoneRule(
                "milestone needs at least one active member before activation",
            ));
        }
        tx.execute(
            "UPDATE milestones SET status = 'open', revision = ?1, actor = ?2, updated_at = ?3
             WHERE project_id = ?4 AND id = ?5",
            params![next_revision, stamp.actor, at_ms, project, id],
        )?;
        let barrier_started = super::milestone_barrier::maybe_start_barrier_after_activate(
            &tx,
            project,
            id,
            next_revision,
            at_ms,
            stamp.actor,
        )?;
        let reason = if barrier_started {
            "Milestone activated and barrier started"
        } else {
            "Milestone activated"
        };
        let result = finish_milestone_write(
            &tx,
            &ReceiptInsert {
                project,
                request_id,
                recovery_key: recovery_key.as_deref(),
                operation: "activate",
                milestone_id: id,
                expected_revision: Some(expected_revision),
                request_digest: &request_digest,
                lane_key: None,
                reason: Some(reason),
                stamp,
            },
        )?;
        tx.commit()?;
        Ok(result)
    }

    /// Reopen an `open` or `qa_failed` milestone back to `draft`, preserving its memberships.
    ///
    /// # Errors
    /// Returns an error if the milestone is missing, revision is stale (unless replaying a
    /// matching write receipt), status does not allow reopening, or the reason is blank.
    pub fn reopen_milestone(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        reason: &str,
        request_id: Option<&str>,
        stamp: WriteAt<'_>,
    ) -> Result<MilestoneWriteResult, StoreError> {
        let request_id = validate_request_id(request_id)?;
        let request_digest = hash_request_digest(&("reopen", id, expected_revision, reason))?;
        let tx = self.write_transaction()?;
        let (row, at_ms, next_revision, recovery_key) = match prepare_revision_write(
            &tx,
            &RevisionWriteSpec {
                project,
                milestone_id: id,
                expected_revision,
                operation: "reopen",
                request_id,
                request_digest: &request_digest,
                stamp,
            },
        )? {
            PreparedRevisionWrite::Replayed(replayed) => return Ok(*replayed),
            PreparedRevisionWrite::Ready {
                row,
                at_ms,
                next_revision,
                recovery_key,
            } => (row, at_ms, next_revision, recovery_key),
        };
        if !matches!(
            row.status,
            MilestoneStatus::Open | MilestoneStatus::QaFailed
        ) {
            return Err(StoreError::MilestoneStateConflict {
                status: row.status.as_str().to_owned(),
                current: row.revision,
            });
        }
        if reason.trim().is_empty() || reason.len() > MAX_TEXT_BYTES {
            return Err(StoreError::PlanningInput);
        }
        tx.execute(
            "UPDATE milestones SET status = 'draft', revision = ?1, actor = ?2, updated_at = ?3
             WHERE project_id = ?4 AND id = ?5",
            params![next_revision, stamp.actor, at_ms, project, id],
        )?;
        let result = finish_milestone_write(
            &tx,
            &ReceiptInsert {
                project,
                request_id,
                recovery_key: recovery_key.as_deref(),
                operation: "reopen",
                milestone_id: id,
                expected_revision: Some(expected_revision),
                request_digest: &request_digest,
                lane_key: None,
                reason: Some(reason),
                stamp,
            },
        )?;
        tx.commit()?;
        Ok(result)
    }

    /// Cancel a `draft`, `open`, or `qa_failed` milestone and end its active memberships.
    ///
    /// # Errors
    /// Returns an error if the milestone is missing, revision is stale (unless replaying a
    /// matching write receipt), status does not allow cancellation, or the reason is blank.
    pub fn cancel_milestone(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        reason: &str,
        request_id: Option<&str>,
        stamp: WriteAt<'_>,
    ) -> Result<MilestoneWriteResult, StoreError> {
        let request_id = validate_request_id(request_id)?;
        let request_digest = hash_request_digest(&("cancel", id, expected_revision, reason))?;
        let tx = self.write_transaction()?;
        let (row, at_ms, next_revision, recovery_key) = match prepare_revision_write(
            &tx,
            &RevisionWriteSpec {
                project,
                milestone_id: id,
                expected_revision,
                operation: "cancel",
                request_id,
                request_digest: &request_digest,
                stamp,
            },
        )? {
            PreparedRevisionWrite::Replayed(replayed) => return Ok(*replayed),
            PreparedRevisionWrite::Ready {
                row,
                at_ms,
                next_revision,
                recovery_key,
            } => (row, at_ms, next_revision, recovery_key),
        };
        if !matches!(
            row.status,
            MilestoneStatus::Draft | MilestoneStatus::Open | MilestoneStatus::QaFailed
        ) {
            return Err(StoreError::MilestoneStateConflict {
                status: row.status.as_str().to_owned(),
                current: row.revision,
            });
        }
        if reason.trim().is_empty() || reason.len() > MAX_TEXT_BYTES {
            return Err(StoreError::PlanningInput);
        }
        tx.execute(
            "UPDATE milestone_lanes
             SET state = 'ended', ended_at = ?1, ended_reason = 'cancelled', ended_by = ?2, reason = ?3
             WHERE project_id = ?4 AND milestone_id = ?5 AND state = 'active'",
            params![at_ms, stamp.actor, reason, project, id],
        )?;
        tx.execute(
            "UPDATE milestones
             SET status = 'cancelled', outcome = 'cancelled', settled_at = ?1,
                 revision = ?2, actor = ?3, updated_at = ?1
             WHERE project_id = ?4 AND id = ?5",
            params![at_ms, next_revision, stamp.actor, project, id],
        )?;
        super::milestone_barrier::record_settled_on_cancel(
            &tx,
            project,
            id,
            next_revision,
            reason,
            stamp.actor,
            at_ms,
        )?;
        let result = finish_milestone_write(
            &tx,
            &ReceiptInsert {
                project,
                request_id,
                recovery_key: recovery_key.as_deref(),
                operation: "cancel",
                milestone_id: id,
                expected_revision: Some(expected_revision),
                request_digest: &request_digest,
                lane_key: None,
                reason: Some(reason),
                stamp,
            },
        )?;
        tx.commit()?;
        Ok(result)
    }
}
