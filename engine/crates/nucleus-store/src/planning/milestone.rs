use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
}

impl MilestoneTargetKind {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::MilestoneQa => "milestone_qa",
            Self::Release => "release",
        }
    }

    pub(super) fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "milestone_qa" => Ok(Self::MilestoneQa),
            "release" => Ok(Self::Release),
            _ => Err(StoreError::PlanningInput(
                crate::planning::INVALID_PLANNING_INPUT,
            )),
        }
    }
}

/// Lifecycle status of a milestone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneStatus {
    Open,
    Qa,
    Ready,
    Settled,
    Cancelled,
}

impl MilestoneStatus {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Qa => "qa",
            Self::Ready => "ready",
            Self::Settled => "settled",
            Self::Cancelled => "cancelled",
        }
    }

    fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "open" => Ok(Self::Open),
            "qa" => Ok(Self::Qa),
            "ready" => Ok(Self::Ready),
            "settled" => Ok(Self::Settled),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(StoreError::PlanningInput(
                crate::planning::INVALID_PLANNING_INPUT,
            )),
        }
    }
}

/// Terminal outcome recorded when a milestone settles or is cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneOutcome {
    Passed,
    ReleaseApproved,
    Held,
    Cancelled,
}

impl MilestoneOutcome {
    fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "passed" => Ok(Self::Passed),
            "release_approved" => Ok(Self::ReleaseApproved),
            "held" => Ok(Self::Held),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(StoreError::PlanningInput(
                crate::planning::INVALID_PLANNING_INPUT,
            )),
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
            _ => Err(StoreError::PlanningInput(
                crate::planning::INVALID_PLANNING_INPUT,
            )),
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
            _ => Err(StoreError::PlanningInput(
                crate::planning::INVALID_PLANNING_INPUT,
            )),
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
    pub complete: bool,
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

/// Durable milestone record and its lane memberships.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Milestone {
    pub project_id: String,
    pub id: String,
    pub revision: i64,
    pub title: String,
    pub scope: String,
    pub target_kind: MilestoneTargetKind,
    pub report_lane_key: String,
    pub status: MilestoneStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<MilestoneOutcome>,
    pub actor: String,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qa_task_id: Option<String>,
    pub members: Vec<MilestoneMember>,
}

/// A create response distinguishes a new milestone from a replay.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMilestoneResult {
    #[serde(flatten)]
    pub milestone: Milestone,
    pub replayed: bool,
}

/// Fields needed to create an open milestone and its members.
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

pub(super) fn read_milestone_row(
    db: &Connection,
    project: &str,
    id: &str,
) -> Result<Option<Milestone>, StoreError> {
    db.query_row(
        "SELECT project_id, id, revision, title, scope, target_kind, report_lane_key,
                status, outcome, actor, created_at, updated_at, settled_at, qa_task_id
         FROM milestones WHERE project_id = ?1 AND id = ?2",
        params![project, id],
        decode_milestone_row,
    )
    .optional()?
    .transpose()
}

fn decode_milestone_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<Milestone, StoreError>> {
    let target_kind: String = row.get(5)?;
    let status: String = row.get(7)?;
    let outcome: Option<String> = row.get(8)?;
    Ok((|| {
        Ok(Milestone {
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
            qa_task_id: row.get(13)?,
            members: Vec::new(),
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
                ml.ended_at, ml.ended_reason, ml.ended_by, ml.reason,
                coalesce(json_extract(pl.snapshot, '$.status') = 'done', 0)
                  AND NOT EXISTS (
                    SELECT 1 FROM lane_runway_items ri
                    WHERE ri.project_id = ml.project_id AND ri.lane_key = ml.lane_key
                      AND ri.status <> 'done'
                  )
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
            row.get::<_, bool>(10)?,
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
            complete,
        ) = row?;
        members.push(MilestoneMember {
            lane_key,
            state: MilestoneMemberState::parse(&state)?,
            lane_status,
            complete,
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

pub(super) fn read_milestone(
    db: &Connection,
    project: &str,
    id: &str,
) -> Result<Option<Milestone>, StoreError> {
    let Some(mut milestone) = read_milestone_row(db, project, id)? else {
        return Ok(None);
    };
    milestone.members = read_members(db, project, id)?;
    Ok(Some(milestone))
}

fn validate_milestone_fields(
    tx: &Transaction<'_>,
    project: &str,
    title: &str,
    scope: &str,
    report_lane_key: Option<&str>,
) -> Result<(), StoreError> {
    if title.trim().is_empty() || title.len() > MAX_TEXT_BYTES || scope.len() > MAX_TEXT_BYTES {
        return Err(StoreError::PlanningInput(
            crate::planning::INVALID_PLANNING_INPUT,
        ));
    }
    let Some(lane_key) = report_lane_key else {
        return Err(StoreError::PlanningInput(
            crate::planning::INVALID_PLANNING_INPUT,
        ));
    };
    if !valid_key(lane_key) || read::<Lane>(tx, LaneRecord, project, lane_key)?.is_none() {
        return Err(StoreError::PlanningInput(
            crate::planning::INVALID_PLANNING_INPUT,
        ));
    }
    Ok(())
}

fn check_lane_joinable(
    tx: &Transaction<'_>,
    project: &str,
    lane_key: &str,
) -> Result<(), StoreError> {
    if !valid_key(lane_key) {
        return Err(StoreError::PlanningInput(
            crate::planning::INVALID_PLANNING_INPUT,
        ));
    }
    let lane = read::<Lane>(tx, LaneRecord, project, lane_key)?.ok_or(
        StoreError::PlanningInput(crate::planning::INVALID_PLANNING_INPUT),
    )?;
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
) -> Result<Milestone, StoreError> {
    let row = read_milestone_row(tx, project, id)?.ok_or(StoreError::PlanningMissing)?;
    if row.revision != expected_revision {
        return Err(StoreError::MilestoneConflict {
            current: row.revision,
        });
    }
    Ok(row)
}

fn require_status(row: &Milestone, status: MilestoneStatus) -> Result<(), StoreError> {
    if row.status != status {
        return Err(StoreError::MilestoneStateConflict {
            status: row.status.as_str().to_owned(),
            current: row.revision,
        });
    }
    Ok(())
}

pub(super) fn record_change(
    tx: &Transaction<'_>,
    project: &str,
    id: &str,
    action: &str,
    details: Value,
    stamp: WriteAt<'_>,
) -> Result<Milestone, StoreError> {
    let milestone = read_milestone(tx, project, id)?.ok_or(StoreError::PlanningMissing)?;
    let mut snapshot = serde_json::to_value(&milestone)?;
    if let (Some(snapshot), Value::Object(details)) = (snapshot.as_object_mut(), details) {
        snapshot.extend(details);
    }
    record_history(
        tx,
        RecordKind::Milestone,
        project,
        id,
        action,
        &serde_json::to_string(&snapshot)?,
        stamp,
    )?;
    Ok(milestone)
}

fn validate_request_id(request_id: Option<&str>) -> Result<Option<&str>, StoreError> {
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
        Some(_) => Err(StoreError::PlanningInput(
            crate::planning::INVALID_PLANNING_INPUT,
        )),
    }
}

fn hash_request_digest<T: Serialize>(payload: &T) -> Result<String, StoreError> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(payload)?)))
}

fn new_milestone_id(prefix: &str) -> Result<String, StoreError> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| StoreError::PlanningConflict)?;
    Ok(format!("{prefix}-{}", hex::encode(bytes)))
}

fn validate_initial_lanes(
    tx: &Transaction<'_>,
    project: &str,
    lanes: &[String],
) -> Result<(), StoreError> {
    let mut seen = BTreeSet::new();
    for lane_key in lanes {
        if !seen.insert(lane_key.as_str()) {
            return Err(StoreError::PlanningInput(
                crate::planning::INVALID_PLANNING_INPUT,
            ));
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

    /// Create a milestone and its initial lanes atomically. Reusing the
    /// request ID with identical input returns the milestone's current state.
    ///
    /// # Errors
    /// Returns an error for invalid input or membership, a request ID reused
    /// with different input, or a failed write.
    pub fn create_milestone(
        &mut self,
        project: &str,
        input: &CreateMilestoneInput,
        request_id: Option<&str>,
        stamp: WriteAt<'_>,
    ) -> Result<CreateMilestoneResult, StoreError> {
        let request_id = validate_request_id(request_id)?.ok_or(StoreError::MilestoneInput(
            "milestone create requires requestId",
        ))?;
        let at_ms = i64::try_from(stamp.at_ms)
            .map_err(|_| StoreError::PlanningInput(crate::planning::INVALID_PLANNING_INPUT))?;
        if let Some(id) = input.id.as_deref()
            && !valid_key(id)
        {
            return Err(StoreError::PlanningInput(
                crate::planning::INVALID_PLANNING_INPUT,
            ));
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
        let previous: Option<(String, String, String)> = tx
            .query_row(
                "SELECT id, create_request_digest, create_actor FROM milestones
             WHERE project_id = ?1 AND create_request_id = ?2",
                params![project, request_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((id, digest, actor)) = previous {
            if digest != request_digest || actor != stamp.actor {
                return Err(StoreError::MilestoneRule(
                    "requestId already used for a different milestone create",
                ));
            }
            let milestone =
                read_milestone(&tx, project, &id)?.ok_or(StoreError::PlanningMissing)?;
            return Ok(CreateMilestoneResult {
                milestone,
                replayed: true,
            });
        }
        validate_milestone_fields(
            &tx,
            project,
            &input.title,
            &input.scope,
            input.report_lane_key.as_deref(),
        )?;
        if input.lanes.is_empty() {
            return Err(StoreError::MilestoneInput(
                "milestone create requires at least one lane",
            ));
        }
        validate_initial_lanes(&tx, project, &input.lanes)?;
        let id = match &input.id {
            Some(id) => id.clone(),
            None => new_milestone_id("ms")?,
        };
        let inserted = tx.execute(
            "INSERT INTO milestones (
                project_id, id, revision, title, scope, target_kind, report_lane_key,
                status, actor, created_at, updated_at, create_request_id, create_request_digest, create_actor
             ) VALUES (?1, ?2, 1, ?3, ?4, ?5, ?6, 'open', ?7, ?8, ?8, ?9, ?10, ?7)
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
                request_id,
                request_digest,
            ],
        )?;
        if inserted == 0 {
            return Err(StoreError::PlanningConflict);
        }
        insert_initial_lanes(&tx, project, &id, &input.lanes, stamp.actor, at_ms)?;
        let milestone = finish_membership_write(
            &tx,
            project,
            &id,
            "create",
            json!({"requestId": request_id}),
            stamp,
        )?;
        tx.commit()?;
        Ok(CreateMilestoneResult {
            milestone,
            replayed: false,
        })
    }

    /// Attach a lane to an open milestone under an exact revision fence.
    ///
    /// # Errors
    /// Returns an error if the milestone is missing, revision is stale, status is not `open`, the lane is missing or dropped, or the
    /// lane is already active in a milestone.
    pub fn attach_milestone_lane(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        lane_key: &str,
        stamp: WriteAt<'_>,
    ) -> Result<Milestone, StoreError> {
        let tx = self.write_transaction()?;
        let row = check_milestone_revision(&tx, project, id, expected_revision)?;
        require_status(&row, MilestoneStatus::Open)?;
        let at_ms = super::wait::timestamp(stamp.at_ms)?;
        check_lane_joinable(&tx, project, lane_key)?;
        tx.execute(
            "INSERT INTO milestone_lanes (
                project_id, milestone_id, lane_key, state, added_revision, added_by, added_at,
                ended_at, ended_reason, ended_by, reason
             ) VALUES (?1, ?2, ?3, 'active', ?4, ?5, ?6, NULL, NULL, NULL, NULL)",
            params![project, id, lane_key, row.revision + 1, stamp.actor, at_ms],
        )?;
        set_active_status(&tx, &row, row.status, row.qa_task_id.as_deref(), stamp)?;
        let milestone = finish_membership_write(
            &tx,
            project,
            id,
            "lane_add",
            json!({"laneKey": lane_key}),
            stamp,
        )?;
        tx.commit()?;
        Ok(milestone)
    }

    /// Detach an active lane from an open milestone with a required reason.
    ///
    /// # Errors
    /// Returns an error if the milestone is missing, revision is stale, status is not `open`, the reason is blank, or the lane is
    /// not active in this milestone.
    pub fn detach_milestone_lane(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        lane_key: &str,
        reason: &str,
        stamp: WriteAt<'_>,
    ) -> Result<Milestone, StoreError> {
        let tx = self.write_transaction()?;
        let row = check_milestone_revision(&tx, project, id, expected_revision)?;
        require_status(&row, MilestoneStatus::Open)?;
        let at_ms = super::wait::timestamp(stamp.at_ms)?;
        if reason.trim().is_empty() || reason.len() > MAX_TEXT_BYTES || !valid_key(lane_key) {
            return Err(StoreError::PlanningInput(
                crate::planning::INVALID_PLANNING_INPUT,
            ));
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
        set_active_status(&tx, &row, row.status, row.qa_task_id.as_deref(), stamp)?;
        let milestone = finish_membership_write(
            &tx,
            project,
            id,
            "lane_remove",
            json!({"laneKey": lane_key, "reason": reason}),
            stamp,
        )?;
        tx.commit()?;
        Ok(milestone)
    }

    /// Cancel an open milestone and end its memberships.
    ///
    /// # Errors
    /// Returns an error for a stale revision, invalid status or reason, or a failed write.
    pub fn cancel_milestone(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        reason: &str,
        stamp: WriteAt<'_>,
    ) -> Result<Milestone, StoreError> {
        if !valid_reason(reason) {
            return Err(StoreError::PlanningInput(
                crate::planning::INVALID_PLANNING_INPUT,
            ));
        }
        let tx = self.write_transaction()?;
        let row = check_milestone_revision(&tx, project, id, expected_revision)?;
        require_status(&row, MilestoneStatus::Open)?;
        let milestone = settle(&tx, &row, MilestoneOutcome::Cancelled, reason, None, stamp)?;
        tx.commit()?;
        Ok(milestone)
    }

    /// Record an operator's decision on a release milestone with accepted QA.
    ///
    /// # Errors
    /// Returns an error for a stale revision, invalid status, reason or quote,
    /// or a failed write.
    pub fn close_milestone(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        input: &CloseMilestoneInput,
        stamp: WriteAt<'_>,
    ) -> Result<Milestone, StoreError> {
        if !valid_reason(&input.reason)
            || input
                .relayed
                .as_deref()
                .is_some_and(|quote| !valid_reason(quote))
        {
            return Err(StoreError::PlanningInput(
                crate::planning::INVALID_PLANNING_INPUT,
            ));
        }
        let tx = self.write_transaction()?;
        let row = check_milestone_revision(&tx, project, id, expected_revision)?;
        require_status(&row, MilestoneStatus::Ready)?;
        let outcome = match input.outcome {
            MilestoneCloseOutcome::ReleaseApproved => Some(MilestoneOutcome::ReleaseApproved),
            MilestoneCloseOutcome::Held => Some(MilestoneOutcome::Held),
            MilestoneCloseOutcome::Redirected => None,
        };
        let milestone = if let Some(outcome) = outcome {
            settle(
                &tx,
                &row,
                outcome,
                &input.reason,
                input.relayed.as_deref(),
                stamp,
            )?
        } else {
            set_active_status(&tx, &row, MilestoneStatus::Open, None, stamp)?;
            notice(
                &tx,
                &row,
                &format!("returned to open on operator direction. {}", input.reason),
                stamp,
            )?;
            record_change(
                &tx,
                project,
                id,
                "redirected",
                json!({
                    "reason": input.reason, "relayed": input.relayed,
                }),
                stamp,
            )?
        };
        tx.commit()?;
        Ok(milestone)
    }
}

/// Operator decision after a release milestone passes QA.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneCloseOutcome {
    #[serde(alias = "approve", alias = "approve_release")]
    ReleaseApproved,
    #[serde(alias = "hold")]
    Held,
    #[serde(alias = "redirect")]
    Redirected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloseMilestoneInput {
    pub outcome: MilestoneCloseOutcome,
    pub reason: String,
    #[serde(default)]
    pub relayed: Option<String>,
}

fn valid_reason(reason: &str) -> bool {
    !reason.trim().is_empty() && reason.len() <= MAX_TEXT_BYTES
}

pub(super) fn set_active_status(
    tx: &Transaction<'_>,
    row: &Milestone,
    status: MilestoneStatus,
    qa_task_id: Option<&str>,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    let at_ms = super::wait::timestamp(stamp.at_ms)?;
    tx.execute(
        "UPDATE milestones SET status = ?1, qa_task_id = ?2, revision = revision + 1,
             actor = ?3, updated_at = ?4 WHERE project_id = ?5 AND id = ?6",
        params![
            status.as_str(),
            qa_task_id,
            stamp.actor,
            at_ms,
            row.project_id,
            row.id
        ],
    )?;
    Ok(())
}

fn finish_membership_write(
    tx: &Transaction<'_>,
    project: &str,
    id: &str,
    action: &str,
    details: Value,
    stamp: WriteAt<'_>,
) -> Result<Milestone, StoreError> {
    let milestone = record_change(tx, project, id, action, details, stamp)?;
    Ok(super::milestone_qa::evaluate_members(tx, &milestone, stamp)?.unwrap_or(milestone))
}

pub(super) fn settle(
    tx: &Transaction<'_>,
    row: &Milestone,
    outcome: MilestoneOutcome,
    reason: &str,
    relayed: Option<&str>,
    stamp: WriteAt<'_>,
) -> Result<Milestone, StoreError> {
    let at_ms = super::wait::timestamp(stamp.at_ms)?;
    let (status, outcome) = match outcome {
        MilestoneOutcome::Cancelled => ("cancelled", "cancelled"),
        MilestoneOutcome::Passed => ("settled", "passed"),
        MilestoneOutcome::ReleaseApproved => ("settled", "release_approved"),
        MilestoneOutcome::Held => ("settled", "held"),
    };
    tx.execute(
        "UPDATE milestone_lanes
         SET state = 'ended', ended_at = ?1, ended_reason = ?2, ended_by = ?3, reason = ?4
         WHERE project_id = ?5 AND milestone_id = ?6 AND state = 'active'",
        params![at_ms, status, stamp.actor, reason, row.project_id, row.id],
    )?;
    tx.execute(
        "UPDATE milestones SET status = ?1, outcome = ?2, settled_at = ?3,
             revision = revision + 1, actor = ?4, updated_at = ?3
         WHERE project_id = ?5 AND id = ?6",
        params![status, outcome, at_ms, stamp.actor, row.project_id, row.id],
    )?;
    notice(
        tx,
        row,
        &format!("closed with outcome `{outcome}`. {reason}"),
        stamp,
    )?;
    record_change(
        tx,
        &row.project_id,
        &row.id,
        status,
        json!({
            "reason": reason, "relayed": relayed,
        }),
        stamp,
    )
}

/// Routes ordinary, durable engine tells to the project's planner.
pub const MILESTONE_NOTICE_PREFIX: &str = "milestone-notice-";

pub(super) fn notice(
    tx: &Transaction<'_>,
    row: &Milestone,
    message: &str,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    let key = format!("{MILESTONE_NOTICE_PREFIX}{}", uuid::Uuid::new_v4());
    let title = super::runway::one_line(&row.title);
    crate::tells::insert_tell_in_tx(
        tx,
        &row.project_id,
        &crate::TellSubmission {
            key: &key,
            sender: "",
            direct: None,
            reply_to: None,
            from_project: &row.project_id,
            text: &format!("Milestone {title} ({}) {message}", row.id),
            recorded_at: super::wait::timestamp(stamp.at_ms)?,
            no_live_planners: &[],
        },
        &key,
    )
}
