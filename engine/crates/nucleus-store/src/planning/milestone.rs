use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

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
    const fn as_str(self) -> &'static str {
        match self {
            Self::MilestoneQa => "milestone_qa",
            Self::Release => "release",
            Self::Checkpoint => "checkpoint",
        }
    }

    fn parse(raw: &str) -> Result<Self, StoreError> {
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
    const fn as_str(self) -> &'static str {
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
    pub members: Vec<MilestoneMember>,
}

/// Fields needed to create a new draft milestone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMilestoneInput {
    pub id: String,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    lane_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}

struct MilestoneRow {
    project_id: String,
    id: String,
    revision: i64,
    title: String,
    scope: String,
    target_kind: MilestoneTargetKind,
    report_lane_key: Option<String>,
    status: MilestoneStatus,
    outcome: Option<MilestoneOutcome>,
    actor: String,
    created_at: i64,
    updated_at: i64,
    settled_at: Option<i64>,
}

fn read_milestone_row(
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

fn read_members(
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

fn check_milestone_revision(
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

fn record_milestone_history(
    tx: &Transaction<'_>,
    project: &str,
    id: &str,
    action: &str,
    lane_key: Option<&str>,
    reason: Option<&str>,
    stamp: WriteAt<'_>,
) -> Result<Milestone, StoreError> {
    let milestone = read_milestone(tx, project, id)?.ok_or(StoreError::PlanningMissing)?;
    let snapshot = serde_json::to_string(&MilestoneHistorySnapshot {
        milestone: &milestone,
        lane_key,
        reason,
    })?;
    record_history(
        tx,
        RecordKind::Milestone,
        project,
        id,
        action,
        &snapshot,
        stamp,
    )?;
    Ok(milestone)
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
    /// # Errors
    /// Returns an error if input validation fails, the milestone ID already exists,
    /// or any initial lane violates membership rules.
    pub fn create_milestone(
        &mut self,
        project: &str,
        input: &CreateMilestoneInput,
        stamp: WriteAt<'_>,
    ) -> Result<Milestone, StoreError> {
        let at_ms = i64::try_from(stamp.at_ms).map_err(|_| StoreError::PlanningInput)?;
        if !valid_key(&input.id) {
            return Err(StoreError::PlanningInput);
        }
        let tx = self.write_transaction()?;
        validate_milestone_fields(
            &tx,
            project,
            &input.title,
            &input.scope,
            input.target_kind,
            input.report_lane_key.as_deref(),
        )?;
        let mut seen = BTreeSet::new();
        for lane_key in &input.lanes {
            if !seen.insert(lane_key.as_str()) {
                return Err(StoreError::PlanningInput);
            }
            check_lane_joinable(&tx, project, lane_key)?;
        }
        let inserted = tx.execute(
            "INSERT INTO milestones (
                project_id, id, revision, title, scope, target_kind, report_lane_key,
                status, outcome, actor, created_at, updated_at, settled_at
             ) VALUES (?1, ?2, 1, ?3, ?4, ?5, ?6, 'draft', NULL, ?7, ?8, ?8, NULL)
             ON CONFLICT(project_id, id) DO NOTHING",
            params![
                project,
                input.id,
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
        for lane_key in &input.lanes {
            tx.execute(
                "INSERT INTO milestone_lanes (
                    project_id, milestone_id, lane_key, state, added_revision, added_by, added_at,
                    ended_at, ended_reason, ended_by, reason
                 ) VALUES (?1, ?2, ?3, 'active', 1, ?4, ?5, NULL, NULL, NULL, NULL)",
                params![project, input.id, lane_key, stamp.actor, at_ms],
            )?;
        }
        let saved = record_milestone_history(
            &tx,
            project,
            &input.id,
            "create",
            None,
            Some("Milestone created"),
            stamp,
        )?;
        tx.commit()?;
        Ok(saved)
    }

    /// Replace a draft milestone's editable fields under an exact revision fence.
    ///
    /// # Errors
    /// Returns an error if the milestone is missing, revision is stale, status is not `draft`,
    /// or input validation fails.
    pub fn update_milestone(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        input: &UpdateMilestoneInput,
        stamp: WriteAt<'_>,
    ) -> Result<Milestone, StoreError> {
        let at_ms = i64::try_from(stamp.at_ms).map_err(|_| StoreError::PlanningInput)?;
        let tx = self.write_transaction()?;
        let row = check_milestone_revision(&tx, project, id, expected_revision)?;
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
        let next_revision = row
            .revision
            .checked_add(1)
            .ok_or(StoreError::PlanningConflict)?;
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
        let saved = record_milestone_history(&tx, project, id, "edit", None, Some(reason), stamp)?;
        tx.commit()?;
        Ok(saved)
    }

    /// Attach a lane to a draft milestone under an exact revision fence.
    ///
    /// # Errors
    /// Returns an error if the milestone is missing, revision is stale, status is not `draft`,
    /// the lane is missing or dropped, or the lane is already active in a milestone.
    pub fn attach_milestone_lane(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        lane_key: &str,
        stamp: WriteAt<'_>,
    ) -> Result<Milestone, StoreError> {
        let at_ms = i64::try_from(stamp.at_ms).map_err(|_| StoreError::PlanningInput)?;
        let tx = self.write_transaction()?;
        let row = check_milestone_revision(&tx, project, id, expected_revision)?;
        require_draft(&row)?;
        check_lane_joinable(&tx, project, lane_key)?;
        let next_revision = row
            .revision
            .checked_add(1)
            .ok_or(StoreError::PlanningConflict)?;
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
        let saved = record_milestone_history(
            &tx,
            project,
            id,
            "lane_add",
            Some(lane_key),
            Some("Lane attached"),
            stamp,
        )?;
        tx.commit()?;
        Ok(saved)
    }

    /// Detach an active lane from a draft milestone with a required reason.
    ///
    /// # Errors
    /// Returns an error if the milestone is missing, revision is stale, status is not `draft`,
    /// the reason is blank, or the lane is not active in this milestone.
    pub fn detach_milestone_lane(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        lane_key: &str,
        reason: &str,
        stamp: WriteAt<'_>,
    ) -> Result<Milestone, StoreError> {
        let at_ms = i64::try_from(stamp.at_ms).map_err(|_| StoreError::PlanningInput)?;
        let tx = self.write_transaction()?;
        let row = check_milestone_revision(&tx, project, id, expected_revision)?;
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
        let next_revision = row
            .revision
            .checked_add(1)
            .ok_or(StoreError::PlanningConflict)?;
        tx.execute(
            "UPDATE milestones SET revision = ?1, actor = ?2, updated_at = ?3
             WHERE project_id = ?4 AND id = ?5",
            params![next_revision, stamp.actor, at_ms, project, id],
        )?;
        let saved = record_milestone_history(
            &tx,
            project,
            id,
            "lane_remove",
            Some(lane_key),
            Some(reason),
            stamp,
        )?;
        tx.commit()?;
        Ok(saved)
    }

    /// Activate a draft milestone into `open` status when it has at least one active member.
    ///
    /// # Errors
    /// Returns an error if the milestone is missing, revision is stale, status is not `draft`,
    /// or the milestone has no active members.
    pub fn activate_milestone(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        stamp: WriteAt<'_>,
    ) -> Result<Milestone, StoreError> {
        let at_ms = i64::try_from(stamp.at_ms).map_err(|_| StoreError::PlanningInput)?;
        let tx = self.write_transaction()?;
        let row = check_milestone_revision(&tx, project, id, expected_revision)?;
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
        let next_revision = row
            .revision
            .checked_add(1)
            .ok_or(StoreError::PlanningConflict)?;
        tx.execute(
            "UPDATE milestones SET status = 'open', revision = ?1, actor = ?2, updated_at = ?3
             WHERE project_id = ?4 AND id = ?5",
            params![next_revision, stamp.actor, at_ms, project, id],
        )?;
        let saved = record_milestone_history(
            &tx,
            project,
            id,
            "activate",
            None,
            Some("Milestone activated"),
            stamp,
        )?;
        tx.commit()?;
        Ok(saved)
    }

    /// Reopen an `open` or `qa_failed` milestone back to `draft`, preserving its memberships.
    ///
    /// # Errors
    /// Returns an error if the milestone is missing, revision is stale, status does not allow
    /// reopening, or the reason is blank.
    pub fn reopen_milestone(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        reason: &str,
        stamp: WriteAt<'_>,
    ) -> Result<Milestone, StoreError> {
        let at_ms = i64::try_from(stamp.at_ms).map_err(|_| StoreError::PlanningInput)?;
        let tx = self.write_transaction()?;
        let row = check_milestone_revision(&tx, project, id, expected_revision)?;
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
        let next_revision = row
            .revision
            .checked_add(1)
            .ok_or(StoreError::PlanningConflict)?;
        tx.execute(
            "UPDATE milestones SET status = 'draft', revision = ?1, actor = ?2, updated_at = ?3
             WHERE project_id = ?4 AND id = ?5",
            params![next_revision, stamp.actor, at_ms, project, id],
        )?;
        let saved =
            record_milestone_history(&tx, project, id, "reopen", None, Some(reason), stamp)?;
        tx.commit()?;
        Ok(saved)
    }

    /// Cancel a `draft`, `open`, or `qa_failed` milestone and end its active memberships.
    ///
    /// # Errors
    /// Returns an error if the milestone is missing, revision is stale, status does not allow
    /// cancellation, or the reason is blank.
    pub fn cancel_milestone(
        &mut self,
        project: &str,
        id: &str,
        expected_revision: i64,
        reason: &str,
        stamp: WriteAt<'_>,
    ) -> Result<Milestone, StoreError> {
        let at_ms = i64::try_from(stamp.at_ms).map_err(|_| StoreError::PlanningInput)?;
        let tx = self.write_transaction()?;
        let row = check_milestone_revision(&tx, project, id, expected_revision)?;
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
        let next_revision = row
            .revision
            .checked_add(1)
            .ok_or(StoreError::PlanningConflict)?;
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
        let saved =
            record_milestone_history(&tx, project, id, "cancel", None, Some(reason), stamp)?;
        tx.commit()?;
        Ok(saved)
    }
}
