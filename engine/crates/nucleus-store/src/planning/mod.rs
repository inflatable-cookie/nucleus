//! Project-scoped planning records and their append-only history.

pub(super) mod decisions;
mod lane_tells;
mod legacy;
mod milestone;
mod milestone_qa;
mod model;
mod runway;
pub(crate) mod runway_loop;
mod wait;
pub(crate) use legacy::upgrade_sequence_steps_v25;
pub(super) use legacy::{
    RETIRE_SCHEMA, SEQUENCE_EXECUTION_SCHEMA, SEQUENCE_SCHEMA, SEQUENCE_STEPS_SCHEMA,
};
pub use milestone::*;
pub use milestone_qa::{PendingMilestoneQaAdmission, QaTaskAdmission};
pub use runway::*;
pub use runway_loop::{PendingLaneWake, RUNWAY_WAKEUP_PREFIX, RunwayWakeup};
pub use wait::WaitObservation;
pub(super) const MILESTONE_ROW_SCHEMA: &str = include_str!("milestone_row.sql");
pub(super) const MILESTONE_SCHEMA: &str = include_str!("milestone.sql");
pub(super) const RUNWAY_LOOP_SCHEMA: &str = include_str!("runway_loop.sql");
pub(super) const RUNWAY_SCHEMA: &str = include_str!("runway.sql");
pub(super) const RUNWAY_MIGRATION: &str = include_str!("runway_v26.sql");
mod removal;
mod retention;

use std::collections::BTreeSet;

use nucleus_core::{Role, Task};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{EventDraft, Store, StoreError, TaskAdmissionFacts, decode_error};

pub use decisions::{USAGE_APPROVE, UsagePermission};
pub use model::*;
pub use removal::{ProjectRemoval, ProjectRemovalConfirmation, RemovalCleanup, RemovalTask};

/// Space for legacy Markdown even when every character uses four UTF-8 bytes.
pub const MAX_TEXT_BYTES: usize = 4_000_000;

/// Error message returned when a planning Markdown write receives empty or whitespace-only text.
pub const EMPTY_MARKDOWN_ERROR: &str = "Markdown on stdin was empty; nothing changed";

/// Default message for invalid planning inputs.
pub(crate) const INVALID_PLANNING_INPUT: &str = "planning input is invalid";

pub(super) const SCHEMA: &str = include_str!("schema.sql");
pub(super) const RUN_PAPERCUT_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS run_papercut_requests (
  request_key TEXT PRIMARY KEY,
  project TEXT NOT NULL,
  item_id TEXT NOT NULL,
  FOREIGN KEY (project, item_id) REFERENCES planning_items(project, id)
) STRICT;";

use RecordKind::{
    Decision as DecisionRecord, Item as ItemRecord, Lane as LaneRecord, Plan as PlanRecord,
};

const ITEM_VIEW: &str = "SELECT i.snapshot, c.created_at, c.updated_at, c.version
    FROM planning_items i JOIN planning_record_clocks c
    ON c.project=i.project AND c.kind='item' AND c.id=i.id";

/// The plan fields, runway and audit stamp that
/// [`Store::put_lane_with_options`] writes with a lane document.
#[derive(Debug, Clone, Copy)]
pub struct LaneWriteOptions<'a> {
    pub plan_fields: &'a LanePlanFields,
    pub runway: Option<&'a [RunwayItemInput]>,
    pub stamp: WriteAt<'a>,
}

/// The assessment send that [`Store::assess_item`] records with its planner tell.
#[derive(Clone, Copy)]
pub struct ItemAssessment<'a> {
    pub version: Option<i64>,
    pub recipient: &'a str,
    pub stamp: WriteAt<'a>,
    pub tell: &'a crate::TellSubmission<'a>,
    pub tell_id: &'a str,
}

impl Store {
    /// Read the project's ordered plan. An unset plan has version zero.
    ///
    /// # Errors
    /// Returns an error if the plan cannot be read.
    pub fn plan(&self, project: &str) -> Result<Plan, StoreError> {
        Ok(read(&self.connection, PlanRecord, project, project)?.unwrap_or_default())
    }

    /// Find the last saved step and latest close time for each closed lane.
    ///
    /// # Errors
    /// Returns an error if the retained planning records cannot be read.
    pub fn finished_plan_lanes(
        &self,
        project: &str,
        lanes: &[Lane],
    ) -> Result<Vec<(PlanLane, Option<i64>)>, StoreError> {
        let clock: i64 = self.connection.query_row(
            "SELECT coalesce((SELECT version FROM planning_record_clocks WHERE project=?1 AND kind='plan' AND id=?1), 0)",
            [project], |row| row.get(0),
        )?;
        if self
            .plan_steps
            .borrow()
            .get(project)
            .is_none_or(|(version, _)| *version != clock)
        {
            let mut query = self.connection.prepare_cached(
                "SELECT json_object('key', coalesce(json_extract(entry.value, '$.key'), json_extract(entry.value, '$.lane')),
                                    'horizon', coalesce(json_extract(entry.value, '$.horizon'), 'now'),
                                    'doneWhen', coalesce(json_extract(entry.value, '$.doneWhen'), ''),
                                    'statusNote', coalesce(json_extract(entry.value, '$.statusNote'), json_extract(entry.value, '$.note'), ''))
                 FROM planning_history h, json_each(coalesce(json_extract(h.snapshot, '$.lanes'), json_extract(h.snapshot, '$.entries'))) entry
                 WHERE h.project=?1 AND h.kind='plan' AND h.id=?1
                 ORDER BY CAST(json_extract(h.snapshot, '$.version') AS INTEGER) DESC, h.sequence DESC",
            )?;
            let steps = query.query_map([project], |row| decode::<PlanLane>(row, 0))?;
            let mut keys = BTreeSet::new();
            let mut latest = Vec::new();
            for step in steps {
                let step = step?;
                if keys.insert(step.key.clone()) {
                    latest.push(step);
                }
            }
            self.plan_steps
                .borrow_mut()
                .insert(project.to_owned(), (clock, latest));
        }
        let cache = self.plan_steps.borrow();
        let Some((_, steps)) = cache.get(project) else {
            return Ok(Vec::new());
        };
        let mut result = Vec::new();
        for lane in lanes {
            let status = match lane.disposition {
                LaneDisposition::Done { .. } => "done",
                LaneDisposition::Dropped { .. } => "dropped",
                LaneDisposition::Open => continue,
            };
            if let Some(step) = steps.iter().find(|step| step.key == lane.key) {
                let closed_at = self.connection.query_row(
                    "SELECT at_ms FROM planning_history WHERE project=?1 AND kind='lane' AND id=?2
                     AND action='status' AND json_extract(snapshot, '$.status')=?3
                     ORDER BY sequence DESC LIMIT 1",
                    params![project, lane.key, status], |row| row.get(0),
                ).optional()?;
                result.push((step.clone(), closed_at));
            }
        }
        result.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.key.cmp(&b.0.key)));
        Ok(result)
    }

    /// Replace the ordered plan if the supplied version is current.
    ///
    /// # Errors
    /// Returns an error for a stale version, invalid completion criterion, unknown or repeated lane, or database failure.
    pub fn set_plan(
        &mut self,
        project: &str,
        mut input: Plan,
        stamp: WriteAt<'_>,
    ) -> Result<Plan, StoreError> {
        let tx = self.write_transaction()?;
        let current: Plan = read(&tx, PlanRecord, project, project)?.unwrap_or_default();
        input.version = next_version(current.version, input.version)?;
        let mut keys = BTreeSet::new();
        for entry in &input.lanes {
            if !valid_done_when(&entry.done_when)
                || !keys.insert(&entry.key)
                || read::<Lane>(&tx, LaneRecord, project, &entry.key)?.is_none()
            {
                return Err(StoreError::PlanningInput(INVALID_PLANNING_INPUT));
            }
        }
        save(&tx, PlanRecord, project, project, "set", &input, stamp)?;
        tx.commit()?;
        Ok(input)
    }

    /// Read a project's lanes by key, including closed lanes.
    ///
    /// # Errors
    /// Returns an error if the lanes cannot be read.
    pub fn lanes(&self, project: &str) -> Result<Vec<Lane>, StoreError> {
        list(&self.connection, LaneRecord, project)
    }

    /// Read one current lane by its project and key.
    ///
    /// # Errors
    /// Returns an error if the database cannot read the lane.
    pub fn lane(&self, project: &str, key: &str) -> Result<Option<Lane>, StoreError> {
        read(&self.connection, LaneRecord, project, key)
    }

    /// Read the prompt context for a lane without loading its document.
    ///
    /// # Errors
    /// Returns an error if the lane metadata cannot be read.
    pub fn lane_context(
        &self,
        project: &str,
        key: &str,
    ) -> Result<Option<(String, String)>, StoreError> {
        Ok(self
            .connection
            .query_row(
                "SELECT json_extract(snapshot,'$.title'), json_extract(snapshot,'$.aim')
             FROM planning_lanes WHERE project = ?1 AND id = ?2",
                params![project, key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    /// Read the exact document version, including versions since superseded.
    ///
    /// # Errors
    /// Returns an error when the supplied version or stored record cannot be read.
    pub fn lane_version(
        &self,
        project: &str,
        key: &str,
        version: u64,
    ) -> Result<Option<Lane>, StoreError> {
        lane_version(&self.connection, project, key, version)
    }

    /// Read the exact document version, distinguishing a missing lane from a
    /// version that has been pruned or is no longer retained in history.
    ///
    /// # Errors
    /// Returns [`StoreError::PlanningMissing`] when no lane or lane history exists,
    /// [`StoreError::LaneVersionNotRetained`] when the lane exists without that version,
    /// or a database error.
    pub fn lane_version_checked(
        &self,
        project: &str,
        key: &str,
        version: u64,
    ) -> Result<Lane, StoreError> {
        if let Some(lane) = self.lane_version(project, key, version)? {
            return Ok(lane);
        }
        if self.lane_exists(project, key)? {
            Err(StoreError::LaneVersionNotRetained {
                key: key.to_owned(),
                version,
            })
        } else {
            Err(StoreError::PlanningMissing)
        }
    }

    /// List retained document versions for a lane, newest first, with version,
    /// write time, actor and UTF-8 document byte length.
    ///
    /// # Errors
    /// Returns [`StoreError::PlanningMissing`] when no lane or lane history exists,
    /// or a database error.
    pub fn lane_versions(
        &self,
        project: &str,
        key: &str,
    ) -> Result<Vec<LaneVersionSummary>, StoreError> {
        if !self.lane_exists(project, key)? {
            return Err(StoreError::PlanningMissing);
        }
        let mut query = self.connection.prepare_cached(
            "SELECT CAST(json_extract(snapshot, '$.version') AS INTEGER) AS version,
                    at_ms,
                    actor,
                    length(CAST(coalesce(json_extract(snapshot, '$.document'), '') AS BLOB)) AS document_bytes
             FROM planning_history
             WHERE project = ?1 AND kind = 'lane' AND id = ?2
               AND json_extract(snapshot, '$.version') IS NOT NULL
             ORDER BY version DESC, (action = 'status') ASC, sequence DESC",
        )?;
        let rows = query.query_map(params![project, key], |row| {
            let version: i64 = row.get(0)?;
            let at_ms: i64 = row.get(1)?;
            let actor: String = row.get(2)?;
            let document_bytes: i64 = row.get(3)?;
            Ok((version, at_ms, actor, document_bytes))
        })?;
        let mut seen = BTreeSet::new();
        let mut versions = Vec::new();
        for row in rows {
            let (version, at_ms, actor, document_bytes) = row?;
            let Ok(version) = u64::try_from(version) else {
                continue;
            };
            if seen.insert(version) {
                versions.push(LaneVersionSummary {
                    version,
                    at_ms,
                    actor,
                    document_bytes: usize::try_from(document_bytes).unwrap_or(0),
                });
            }
        }
        Ok(versions)
    }

    fn lane_exists(&self, project: &str, key: &str) -> Result<bool, StoreError> {
        let exists: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM planning_lanes WHERE project = ?1 AND id = ?2)
             OR EXISTS(SELECT 1 FROM planning_history WHERE project = ?1 AND kind = 'lane' AND id = ?2)",
            params![project, key],
            |row| row.get(0),
        )?;
        Ok(exists)
    }

    /// Write the lane document and its metadata at the expected version.
    ///
    /// # Errors
    /// Returns an error for a stale version, invalid input, or database failure.
    pub fn put_lane(
        &mut self,
        project: &str,
        key: &str,
        version: u64,
        document: LaneDocument,
        stamp: WriteAt<'_>,
    ) -> Result<Lane, StoreError> {
        self.put_lane_with_runway(project, key, version, document, None, stamp)
    }

    /// Save the lane document and replace its upcoming runway in the same transaction.
    ///
    /// # Errors
    /// Returns an error if either edit is invalid, stale, or fails to commit.
    pub fn put_lane_with_runway(
        &mut self,
        project: &str,
        key: &str,
        version: u64,
        document: LaneDocument,
        runway: Option<&[RunwayItemInput]>,
        stamp: WriteAt<'_>,
    ) -> Result<Lane, StoreError> {
        self.put_lane_with_options(
            project,
            key,
            version,
            document,
            LaneWriteOptions {
                plan_fields: &LanePlanFields::default(),
                runway,
                stamp,
            },
        )
    }

    /// Save the lane document, update any supplied plan fields (last write wins
    /// per field, without a plan version), and replace its upcoming runway in
    /// one transaction.
    ///
    /// # Errors
    /// Returns an error if any edit is invalid, stale, or fails to commit.
    pub fn put_lane_with_options(
        &mut self,
        project: &str,
        key: &str,
        version: u64,
        document: LaneDocument,
        options: LaneWriteOptions<'_>,
    ) -> Result<Lane, StoreError> {
        let LaneWriteOptions {
            plan_fields,
            runway,
            stamp,
        } = options;
        if document.document.trim().is_empty() {
            return Err(StoreError::PlanningInput(EMPTY_MARKDOWN_ERROR));
        }
        if !valid_key(key)
            || document.title.trim().is_empty()
            || document.aim.trim().is_empty()
            || document.document.len() > MAX_TEXT_BYTES
            || !plan_fields.done_when.as_deref().is_none_or(valid_done_when)
        {
            return Err(StoreError::PlanningInput(INVALID_PLANNING_INPUT));
        }
        let tx = self.write_transaction()?;
        let current: Option<Lane> = read(&tx, LaneRecord, project, key)?;
        let lane = Lane {
            key: key.into(),
            version: next_version(current.as_ref().map_or(0, |lane| lane.version), version)?,
            document,
            disposition: current.map_or_else(LaneDisposition::default, |lane| lane.disposition),
        };
        save(&tx, LaneRecord, project, key, "put", &lane, stamp)?;
        if !plan_fields.is_empty() {
            let mut plan: Plan = read(&tx, PlanRecord, project, project)?.unwrap_or_default();
            plan.version = plan
                .version
                .checked_add(1)
                .ok_or(StoreError::PlanningConflict)?;
            if let Some(existing) = plan.lanes.iter_mut().find(|entry| entry.key == key) {
                if let Some(horizon) = plan_fields.horizon {
                    existing.horizon = horizon;
                }
                if let Some(done_when) = &plan_fields.done_when {
                    existing.done_when.clone_from(done_when);
                }
                if let Some(status_note) = &plan_fields.status_note {
                    existing.status_note.clone_from(status_note);
                }
            } else {
                plan.lanes.push(PlanLane {
                    key: key.into(),
                    horizon: plan_fields.horizon.unwrap_or(Horizon::Now),
                    done_when: plan_fields.done_when.clone().unwrap_or_default(),
                    status_note: plan_fields.status_note.clone().unwrap_or_default(),
                });
            }
            save(&tx, PlanRecord, project, project, "set", &plan, stamp)?;
        }
        if let Some(upcoming) = runway
            && replace_runway(&tx, project, key, upcoming, stamp)?
        {
            milestone_qa::on_member_changed(&tx, project, key, stamp)?;
        }
        runway_loop::lane_acted(
            &tx,
            project,
            key,
            stamp.actor,
            wait::timestamp(stamp.at_ms)?,
        )?;
        tx.commit()?;
        Ok(lane)
    }

    /// Change the lane status without changing the document version.
    ///
    /// # Errors
    /// Returns an error if the lane is missing, the closing note is blank, or the write fails.
    pub fn set_lane_status(
        &mut self,
        project: &str,
        key: &str,
        disposition: LaneDisposition,
        stamp: WriteAt<'_>,
    ) -> Result<Lane, StoreError> {
        match &disposition {
            LaneDisposition::Done { note } | LaneDisposition::Dropped { note }
                if note.trim().is_empty() =>
            {
                return Err(StoreError::PlanningInput(INVALID_PLANNING_INPUT));
            }
            _ => {}
        }
        let tx = self.write_transaction()?;
        let mut lane: Lane = required(&tx, LaneRecord, project, key)?;
        let status_changed =
            std::mem::discriminant(&lane.disposition) != std::mem::discriminant(&disposition);
        lane.disposition = disposition;
        save(&tx, LaneRecord, project, key, "status", &lane, stamp)?;
        if status_changed {
            milestone_qa::on_member_changed(&tx, project, key, stamp)?;
        }
        runway_loop::lane_acted(
            &tx,
            project,
            key,
            stamp.actor,
            wait::timestamp(stamp.at_ms)?,
        )?;
        tx.commit()?;
        Ok(lane)
    }

    /// Read a project's items, including their current states.
    ///
    /// # Errors
    /// Returns an error if the items cannot be read.
    pub fn items(&self, project: &str) -> Result<Vec<Item>, StoreError> {
        list(&self.connection, ItemRecord, project)
    }

    /// Read item snapshots with their recorded times and latest history sequence.
    ///
    /// # Errors
    /// Returns an error if the items or timestamps cannot be read.
    pub fn items_with_times(&self, project: &str) -> Result<Vec<ItemWithTimes>, StoreError> {
        let mut query = self
            .connection
            .prepare_cached(&format!("{ITEM_VIEW} WHERE i.project = ?1 ORDER BY i.id"))?;
        let rows = query.query_map([project], item_view)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Read item cards with their recorded times, latest history sequence, and bounded preview.
    ///
    /// # Errors
    /// Returns an error if the item cards or timestamps cannot be read.
    pub fn item_cards(&self, project: &str) -> Result<Vec<ItemCard>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT json_remove(i.snapshot, '$.body'),
                    CASE
                      WHEN json_type(i.snapshot, '$.body') = 'text'
                      THEN substr(json_extract(i.snapshot, '$.body'), 1, ?2)
                    END,
                    c.created_at, c.updated_at, c.version
             FROM planning_items i JOIN planning_record_clocks c
             ON c.project=i.project AND c.kind='item' AND c.id=i.id
             WHERE i.project = ?1 ORDER BY i.id",
        )?;
        let limit = i64::try_from(ITEM_PREVIEW_LIMIT).unwrap_or(i64::MAX);
        let rows = query.query_map(params![project, limit], item_card_view)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Read one item by its project and ID.
    ///
    /// # Errors
    /// Returns an error if the item cannot be read.
    pub fn item(&self, project: &str, id: &str) -> Result<Option<Item>, StoreError> {
        read(&self.connection, ItemRecord, project, id)
    }

    /// Read one item snapshot with its recorded times and latest history sequence.
    ///
    /// # Errors
    /// Returns an error if the item or timestamps cannot be read.
    pub fn item_with_times(
        &self,
        project: &str,
        id: &str,
    ) -> Result<Option<ItemWithTimes>, StoreError> {
        item_with_times_in(&self.connection, project, id)
    }

    /// Record a new item. Its author comes from the authenticated write, with the
    /// project whose planner claim authenticated them.
    ///
    /// # Errors
    /// Returns an error for invalid content, a duplicate ID, or database failure.
    pub fn add_item_with_author_project(
        &mut self,
        project: &str,
        id: String,
        kind: ItemKind,
        content: ItemContent,
        author_project_id: Option<String>,
        stamp: WriteAt<'_>,
    ) -> Result<Item, StoreError> {
        validate_item(&content)?;
        let tx = self.write_transaction()?;
        let item = Item {
            id,
            kind,
            author: stamp.actor.into(),
            author_project_id,
            repositories: Vec::new(),
            task_links: Vec::new(),
            source_task: None,
            source_role: None,
            content,
            state: ItemState::Open,
        };
        insert(&tx, ItemRecord, project, &item.id, "add", &item, stamp)?;
        tx.commit()?;
        Ok(item)
    }

    /// Return the existing papercut for a previously admitted run-ticket request.
    ///
    /// # Errors
    /// Returns an error if the database cannot read the request or item.
    pub fn run_papercut_replay(&self, request_key: &str) -> Result<Option<Item>, StoreError> {
        let Some((project, id)) = self
            .connection
            .query_row(
                "SELECT project, item_id FROM run_papercut_requests WHERE request_key = ?1",
                [request_key],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        Ok(Some(required(&self.connection, ItemRecord, &project, &id)?))
    }

    /// Record an open papercut from an authenticated worker or reviewer run,
    /// returning the stored item and whether an identical retry replayed it.
    ///
    /// # Errors
    /// Returns an error for invalid content, a duplicate ID, or database failure.
    #[expect(
        clippy::too_many_arguments,
        reason = "records the project, item, source task role attribution, idempotency key, and audit stamp atomically"
    )]
    pub fn add_run_papercut(
        &mut self,
        project: &str,
        id: String,
        content: ItemContent,
        source_task: &str,
        source_role: Role,
        request_key: &str,
        stamp: WriteAt<'_>,
    ) -> Result<(Item, bool), StoreError> {
        validate_item(&content)?;
        let tx = self.write_transaction()?;
        if let Some((existing_project, existing_id)) = tx
            .query_row(
                "SELECT project, item_id FROM run_papercut_requests WHERE request_key = ?1",
                [request_key],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
        {
            let existing = required(&tx, ItemRecord, &existing_project, &existing_id)?;
            return Ok((existing, true));
        }
        let item = Item {
            id,
            kind: ItemKind::Papercut,
            author: stamp.actor.into(),
            author_project_id: None,
            repositories: Vec::new(),
            task_links: Vec::new(),
            source_task: Some(source_task.into()),
            source_role: Some(source_role),
            content,
            state: ItemState::Open,
        };
        insert(&tx, ItemRecord, project, &item.id, "add", &item, stamp)?;
        tx.execute(
            "INSERT INTO run_papercut_requests (request_key, project, item_id) VALUES (?1, ?2, ?3)",
            params![request_key, project, &item.id],
        )?;
        tx.commit()?;
        Ok((item, false))
    }

    /// Replace the item content, retaining the original author and its prior history.
    /// An expected version restricts the edit to that exact item snapshot.
    ///
    /// # Errors
    /// Returns an error for a missing item, wrong kind or version, invalid content, or database failure.
    pub fn edit_item(
        &mut self,
        project: &str,
        id: &str,
        content: ItemContent,
        expected_version: Option<i64>,
        stamp: WriteAt<'_>,
    ) -> Result<ItemWithTimes, StoreError> {
        validate_item(&content)?;
        let tx = self.write_transaction()?;
        let mut saved = item_row(&tx, project, id)?;
        if expected_version.is_some_and(|version| version != saved.version) {
            return Err(StoreError::PlanningConflict);
        }
        saved.item.content = content;
        save(&tx, ItemRecord, project, id, "edit", &saved.item, stamp)?;
        // save inserts the planning history row last, within this transaction.
        saved.version = tx.last_insert_rowid();
        saved.updated_at_ms = i64::try_from(stamp.at_ms).ok();
        tx.commit()?;
        Ok(saved)
    }

    /// Park or drop an item. A promoted item drops only while its linked task is Cancelled
    /// with no run, and it keeps its source link and history.
    ///
    /// # Errors
    /// Returns an error for a missing item, invalid input, a promoted item whose task is not
    /// settled as Cancelled, or a database failure.
    pub fn set_item_state(
        &mut self,
        project: &str,
        id: &str,
        state: ItemState,
        stamp: WriteAt<'_>,
    ) -> Result<Item, StoreError> {
        self.set_item_state_at_version(project, id, state, None, stamp)
    }

    /// Set an item state only if its current history version matches, when supplied.
    ///
    /// # Errors
    /// Returns a conflict for a stale version or invalid transition, or a store error.
    pub fn set_item_state_at_version(
        &mut self,
        project: &str,
        id: &str,
        state: ItemState,
        version: Option<i64>,
        stamp: WriteAt<'_>,
    ) -> Result<Item, StoreError> {
        let action = match &state {
            ItemState::Parked { reason, .. } if !reason.trim().is_empty() => "park",
            ItemState::Dropped { .. } => "drop",
            _ => return Err(StoreError::PlanningInput(INVALID_PLANNING_INPUT)),
        };
        let tx = self.write_transaction()?;
        let saved = item_row(&tx, project, id)?;
        if version.is_some_and(|version| version != saved.version) {
            return Err(StoreError::PlanningConflict);
        }
        let mut item = saved.item;
        match (&item.state, &state) {
            (ItemState::Promoted { task_id }, ItemState::Dropped { .. })
                if cancelled(&tx, project, id, task_id)? => {}
            (ItemState::Promoted { .. }, _)
            | (ItemState::Dropped { .. }, ItemState::Parked { .. }) => {
                return Err(StoreError::PlanningConflict);
            }
            _ => {}
        }
        item.state = state;
        save(&tx, ItemRecord, project, id, action, &item, stamp)?;
        tx.commit()?;
        Ok(item)
    }

    /// Reopen a parked or dropped item, retaining its prior history.
    ///
    /// # Errors
    /// Returns an error if the item or version is invalid, or the database fails.
    pub fn reopen_item(
        &mut self,
        project: &str,
        id: &str,
        version: Option<i64>,
        note: Option<&str>,
        stamp: WriteAt<'_>,
    ) -> Result<ItemWithTimes, StoreError> {
        let tx = self.write_transaction()?;
        let mut saved = item_row(&tx, project, id)?;
        if version.is_some_and(|version| version != saved.version)
            || !matches!(
                saved.item.state,
                ItemState::Parked { .. } | ItemState::Dropped { .. }
            )
        {
            return Err(StoreError::PlanningConflict);
        }
        saved.item.state = ItemState::Open;
        save(&tx, ItemRecord, project, id, "reopen", &saved.item, stamp)?;
        saved.version = tx.last_insert_rowid();
        saved.updated_at_ms = i64::try_from(stamp.at_ms).ok();
        if let Some(note) = note {
            let mut snapshot = serde_json::to_value(&saved.item)?;
            snapshot["note"] = note.into();
            tx.execute(
                "UPDATE planning_history SET snapshot=?1 WHERE sequence=?2",
                params![snapshot.to_string(), saved.version],
            )?;
        }
        tx.commit()?;
        Ok(saved)
    }

    /// Record an item assessment send and queue its planner tell in one transaction.
    ///
    /// # Errors
    /// Returns an error if the item is missing, closed, at a different version, or the write fails.
    pub fn assess_item(
        &mut self,
        project: &str,
        id: &str,
        assessment: ItemAssessment<'_>,
    ) -> Result<ItemWithTimes, StoreError> {
        let ItemAssessment {
            version,
            recipient,
            stamp,
            tell,
            tell_id,
        } = assessment;
        let tx = self.write_transaction()?;
        let mut saved = item_row(&tx, project, id)?;
        if version.is_some_and(|expected| expected != saved.version)
            || !matches!(saved.item.state, ItemState::Open | ItemState::Parked { .. })
        {
            return Err(StoreError::PlanningConflict);
        }
        let mut snapshot = serde_json::to_value(&saved.item)?;
        snapshot["recipient"] = recipient.into();
        snapshot["tell"] = tell.key.into();
        record_history(
            &tx,
            ItemRecord,
            project,
            id,
            "assess",
            &snapshot.to_string(),
            stamp,
        )?;
        saved.version = tx.last_insert_rowid();
        saved.updated_at_ms = i64::try_from(stamp.at_ms).ok();
        crate::tells::insert_tell_in_tx(&tx, project, tell, tell_id)?;
        tx.commit()?;
        Ok(saved)
    }

    /// Record on the item why an assessment send is waiting for a planner, or with no
    /// cause, that it reached one. Each entry names the history entry of its send.
    /// Returns the item when this changed what that send shows.
    ///
    /// # Errors
    /// Returns an error if the item or its history cannot be read or written.
    pub fn record_assess_outcome(
        &mut self,
        send: &crate::TellDelivery,
        cause: Option<&str>,
        stamp: WriteAt<'_>,
    ) -> Result<Option<String>, StoreError> {
        let project = &send.to_project;
        let tx = self.write_transaction()?;
        // A send queued by an earlier engine left no key on its history entry. That entry
        // and its message were written together, with one time and the item named first.
        let origin = tx
            .query_row(
                "SELECT sequence, id FROM planning_history
                 WHERE project = ?1 AND kind = 'item' AND action = 'assess'
                 AND (json_extract(snapshot, '$.tell') = ?2
                      OR (json_extract(snapshot, '$.tell') IS NULL AND at_ms = ?3
                          AND (instr(?4, 'Assess Lead ' || id || ' in ') = 1
                               OR instr(?4, 'Assess Papercut ' || id || ' in ') = 1)))",
                params![project, send.request_key, send.recorded_at, send.text],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((origin, id)) = origin else {
            return Ok(None);
        };
        let recorded = tx
            .query_row(
                "SELECT json_extract(snapshot, '$.cause') FROM planning_history
                 WHERE project = ?1 AND kind = 'item' AND id = ?2
                 AND json_extract(snapshot, '$.send') = ?3 ORDER BY sequence DESC LIMIT 1",
                params![project, id, origin],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        // A retry with the same cause adds nothing, and only a waiting send can arrive.
        if recorded.as_deref() == cause {
            return Ok(None);
        }
        let item: Item = required(&tx, ItemRecord, project, &id)?;
        let mut snapshot = serde_json::to_value(&item)?;
        snapshot["send"] = origin.into();
        let action = if let Some(cause) = cause {
            snapshot["cause"] = cause.into();
            "assess_blocked"
        } else {
            "assess_reached"
        };
        record_history(
            &tx,
            ItemRecord,
            project,
            &id,
            action,
            &snapshot.to_string(),
            stamp,
        )?;
        tx.commit()?;
        Ok(Some(id))
    }

    /// Promote the item and its admission facts atomically, saving any changed source body.
    ///
    /// # Errors
    /// Returns an error if the item is ineligible, stale, or admission fails.
    pub fn promote_item_with_facts(
        &mut self,
        source: &ItemSource,
        check: PromotionCheck<'_>,
        task: &Task,
        event: &EventDraft,
        stamp: WriteAt<'_>,
        facts: TaskAdmissionFacts<'_>,
    ) -> Result<(Item, i64), StoreError> {
        self.promote_planning_item(source, check, task, event, stamp, facts)
    }

    /// Atomically admit an item and record its promotion.
    ///
    /// # Errors
    /// Returns an error if the item changed or admission fails.
    pub fn promote_planning_item(
        &mut self,
        source: &ItemSource,
        check: PromotionCheck<'_>,
        task: &Task,
        event: &EventDraft,
        stamp: WriteAt<'_>,
        facts: TaskAdmissionFacts<'_>,
    ) -> Result<(Item, i64), StoreError> {
        let tx = self.write_transaction()?;
        let ItemSource {
            project_id: project,
            item_id: id,
        } = source;
        let ItemWithTimes {
            mut item, version, ..
        } = item_row(&tx, project, id)?;
        if !matches!(item.state, ItemState::Open | ItemState::Parked { .. })
            || source_task(&tx, source)?.is_some()
            || item.content.body != check.body
            || check.version.is_some_and(|expected| expected != version)
        {
            return Err(StoreError::PlanningConflict);
        }
        if let Some(body) = check.source_body {
            item.content.body = body.into();
        }
        let number = match crate::admit_in_runway(&tx, task, event, facts) {
            Ok(number) => number,
            Err(error @ StoreError::RunwayGate { .. }) => {
                // The gate check happens before any write; commit only the mode change.
                tx.commit()?;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        link_task(&tx, source, &task.identity().id)?;
        item.state = ItemState::Promoted {
            task_id: task.identity().id.clone(),
        };
        save(&tx, ItemRecord, project, id, "promote", &item, stamp)?;
        tx.commit()?;
        Ok((item, number))
    }

    /// Lanes selected at admission or inherited from a promoted task's source item.
    ///
    /// # Errors
    /// Returns an error if the joined planning rows cannot be read.
    pub fn task_lane_memberships(&self) -> Result<Vec<(String, String, String)>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT s.task_id, s.project, lane.value FROM planning_task_sources s
             JOIN planning_items i ON i.project=s.project AND i.id=s.item_id
             JOIN json_each(CASE WHEN json_valid(i.snapshot) THEN i.snapshot END, '$.lanes') lane
             WHERE lane.type='text'
             UNION ALL SELECT task_id, project_id, lane_key FROM task_runway_links",
        )?;
        Ok(query
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<_, _>>()?)
    }

    /// Read the task permanently linked to a planning item.
    ///
    /// # Errors
    /// Returns an error if the link cannot be read.
    pub fn source_task(&self, source: &ItemSource) -> Result<Option<String>, StoreError> {
        source_task(&self.connection, source)
    }

    /// Read the planning source of a task admitted by promotion.
    ///
    /// # Errors
    /// Returns an error if the source cannot be read.
    pub fn task_source(&self, task: &str) -> Result<Option<ItemSource>, StoreError> {
        let sql = "SELECT project, item_id FROM planning_task_sources WHERE task_id = ?1";
        Ok(self
            .connection
            .query_row(sql, [task], |row| {
                Ok(ItemSource {
                    project_id: row.get(0)?,
                    item_id: row.get(1)?,
                })
            })
            .optional()?)
    }

    /// Read a record's snapshots in commit order.
    ///
    /// # Errors
    /// Returns an error if the history cannot be read.
    pub fn planning_history(
        &self,
        project: &str,
        kind: RecordKind,
        id: &str,
    ) -> Result<Vec<History>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT sequence, actor, at_ms, action, snapshot FROM planning_history
             WHERE project = ?1 AND kind = ?2 AND id = ?3 ORDER BY sequence",
        )?;
        let history = query.query_map(params![project, kind.as_str(), id], |row| {
            Ok(History {
                sequence: row.get(0)?,
                actor: row.get(1)?,
                at_ms: row.get(2)?,
                action: row.get(3)?,
                snapshot: decode(row, 4)?,
            })
        })?;
        Ok(history.collect::<Result<_, _>>()?)
    }
}

impl RecordKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Lane => "lane",
            Self::Item => "item",
            Self::Decision => "decision",
            Self::Milestone => "milestone",
        }
    }

    const fn table(self) -> Option<&'static str> {
        match self {
            Self::Plan => Some("planning_plans"),
            Self::Lane => Some("planning_lanes"),
            Self::Item => Some("planning_items"),
            Self::Decision => Some("planning_decisions"),
            Self::Milestone => None,
        }
    }
}

fn table_name(kind: RecordKind) -> Result<&'static str, StoreError> {
    kind.table()
        .ok_or(StoreError::PlanningInput(INVALID_PLANNING_INPUT))
}

fn read<T: DeserializeOwned>(
    connection: &Connection,
    kind: RecordKind,
    project: &str,
    id: &str,
) -> Result<Option<T>, StoreError> {
    let mut query = connection.prepare_cached(&format!(
        "SELECT snapshot FROM {} WHERE project = ?1 AND id = ?2",
        table_name(kind)?
    ))?;
    Ok(query
        .query_row([project, id], |row| decode(row, 0))
        .optional()?)
}

fn required<T: DeserializeOwned>(
    connection: &Connection,
    kind: RecordKind,
    project: &str,
    id: &str,
) -> Result<T, StoreError> {
    read(connection, kind, project, id)?.ok_or(StoreError::PlanningMissing)
}

fn list<T: DeserializeOwned>(
    connection: &Connection,
    kind: RecordKind,
    project: &str,
) -> Result<Vec<T>, StoreError> {
    let mut query = connection.prepare_cached(&format!(
        "SELECT snapshot FROM {} WHERE project = ?1 ORDER BY id",
        table_name(kind)?
    ))?;
    let rows = query.query_map([project], |row| decode(row, 0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn decode<T: DeserializeOwned>(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<T> {
    let json = row.get_ref(column)?.as_str()?;
    serde_json::from_str(json).map_err(|error| decode_error(column, error))
}

/// One item with its clock, read inside the write transaction that will change it.
fn item_row(tx: &Connection, project: &str, id: &str) -> Result<ItemWithTimes, StoreError> {
    item_with_times_in(tx, project, id)?.ok_or(StoreError::PlanningMissing)
}

fn item_with_times_in(
    db: &Connection,
    project: &str,
    id: &str,
) -> Result<Option<ItemWithTimes>, StoreError> {
    Ok(db
        .prepare_cached(&format!("{ITEM_VIEW} WHERE i.project = ?1 AND i.id = ?2"))?
        .query_row([project, id], item_view)
        .optional()?)
}

fn item_view(row: &rusqlite::Row<'_>) -> rusqlite::Result<ItemWithTimes> {
    Ok(ItemWithTimes {
        item: decode(row, 0)?,
        created_at_ms: row.get(1)?,
        updated_at_ms: row.get(2)?,
        version: row.get(3)?,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemCardSnapshot {
    id: String,
    kind: ItemKind,
    title: String,
    #[serde(default)]
    lanes: Vec<String>,
    #[serde(default)]
    repositories: Vec<String>,
    #[serde(default)]
    task_links: Vec<String>,
    #[serde(flatten)]
    state: ItemState,
}

fn bound_preview(text: &str) -> String {
    let mut utf16_len = 0usize;
    let mut end = 0usize;
    for ch in text.chars() {
        let next = utf16_len + ch.len_utf16();
        if next > ITEM_PREVIEW_LIMIT {
            break;
        }
        utf16_len = next;
        end += ch.len_utf8();
    }
    text[..end].to_owned()
}

fn item_card_view(row: &rusqlite::Row<'_>) -> rusqlite::Result<ItemCard> {
    let snapshot: ItemCardSnapshot = decode(row, 0)?;
    let raw_preview: Option<String> = row.get(1)?;
    Ok(ItemCard {
        id: snapshot.id,
        kind: snapshot.kind,
        title: snapshot.title,
        preview: bound_preview(raw_preview.as_deref().unwrap_or_default()),
        lanes: snapshot.lanes,
        repositories: snapshot.repositories,
        task_links: snapshot.task_links,
        state: snapshot.state,
        created_at_ms: row.get(2)?,
        updated_at_ms: row.get(3)?,
        version: row.get(4)?,
    })
}

fn insert<T: Serialize>(
    tx: &Transaction<'_>,
    kind: RecordKind,
    project: &str,
    id: &str,
    action: &str,
    record: &T,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    let snapshot = serde_json::to_string(record)?;
    let count = tx.execute(
        &format!("INSERT INTO {} (project, id, snapshot) VALUES (?1, ?2, ?3) ON CONFLICT (project, id) DO NOTHING", table_name(kind)?),
        params![project, id, snapshot],
    )?;
    if count == 0 {
        return Err(StoreError::PlanningConflict);
    }
    record_history(tx, kind, project, id, action, &snapshot, stamp)
}

fn save<T: Serialize>(
    tx: &Transaction<'_>,
    kind: RecordKind,
    project: &str,
    id: &str,
    action: &str,
    record: &T,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    let snapshot = serde_json::to_string(record)?;
    tx.execute(
        &format!("INSERT INTO {} (project, id, snapshot) VALUES (?1, ?2, ?3) ON CONFLICT (project, id) DO UPDATE SET snapshot = excluded.snapshot", table_name(kind)?),
        params![project, id, snapshot],
    )?;
    record_history(tx, kind, project, id, action, &snapshot, stamp)
}

fn record_history(
    tx: &Transaction<'_>,
    kind: RecordKind,
    project: &str,
    id: &str,
    action: &str,
    snapshot: &str,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    let at_ms = i64::try_from(stamp.at_ms)
        .map_err(|_| StoreError::PlanningInput(INVALID_PLANNING_INPUT))?;
    tx.execute(
        "INSERT INTO planning_history (sequence, project, kind, id, actor, at_ms, action, snapshot)
         SELECT coalesce(max(version),0)+1, ?1, ?2, ?3, ?4, ?5, ?6, ?7 FROM planning_record_clocks",
        params![
            project,
            kind.as_str(),
            id,
            stamp.actor,
            at_ms,
            action,
            snapshot
        ],
    )?;
    Ok(())
}

/// Whether the item's own link names a task that is Cancelled with no run, read in the
/// caller's write transaction so a concurrent resume cannot interleave.
fn cancelled(tx: &Transaction, project: &str, id: &str, task: &str) -> Result<bool, StoreError> {
    let sql = "SELECT count(*) FROM planning_task_sources s JOIN tasks t ON t.id = s.task_id WHERE s.task_id = ?1 AND s.project = ?2 AND s.item_id = ?3 AND t.phase = 'cancelled' AND t.run IS NULL";
    Ok(tx.query_row(sql, params![task, project, id], |row| row.get::<_, i64>(0))? == 1)
}

fn source_task(db: &Connection, source: &ItemSource) -> Result<Option<String>, StoreError> {
    let sql = "SELECT task_id FROM planning_task_sources WHERE project = ?1 AND item_id = ?2";
    Ok(db
        .query_row(sql, [&source.project_id, &source.item_id], |r| r.get(0))
        .optional()?)
}

fn link_task(tx: &Transaction<'_>, source: &ItemSource, task: &str) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO planning_task_sources (task_id, project, item_id) VALUES (?1, ?2, ?3)",
        params![task, source.project_id, source.item_id],
    )?;
    Ok(())
}

fn next_version(current: u64, expected: u64) -> Result<u64, StoreError> {
    if current != expected {
        return Err(StoreError::PlanningConflict);
    }
    current.checked_add(1).ok_or(StoreError::PlanningConflict)
}

fn validate_item(content: &ItemContent) -> Result<(), StoreError> {
    if content.body.trim().is_empty() {
        return Err(StoreError::PlanningInput(EMPTY_MARKDOWN_ERROR));
    }
    if content.title.trim().is_empty()
        || content.body.len() > MAX_TEXT_BYTES
        || !content.lanes.iter().all(|key| valid_key(key))
        || content.lanes.iter().collect::<BTreeSet<_>>().len() != content.lanes.len()
    {
        return Err(StoreError::PlanningInput(INVALID_PLANNING_INPUT));
    }
    Ok(())
}

fn valid_done_when(done_when: &str) -> bool {
    // Match the board's 300 UTF-16 code unit limit (Spec 041).
    !done_when.contains(['\r', '\n']) && done_when.encode_utf16().nth(300).is_none()
}

#[must_use]
pub fn valid_key(key: &str) -> bool {
    crate::bounded_key(key, 128)
}

pub(crate) fn verify_report_baselines(
    db: &Connection,
    report: &nucleus_core::ReportTask,
) -> Result<(), StoreError> {
    for pin in &report.baselines {
        let matched = lane_version(db, &report.project, &pin.key, pin.version)?
            .is_some_and(|lane| lane.artifact() == *pin);
        if !matched {
            return Err(StoreError::BaselineUnavailable {
                key: pin.key.clone(),
                version: pin.version,
            });
        }
    }
    Ok(())
}

fn lane_version(
    db: &Connection,
    project: &str,
    key: &str,
    version: u64,
) -> Result<Option<Lane>, StoreError> {
    if let Some(lane) =
        read::<Lane>(db, LaneRecord, project, key)?.filter(|lane| lane.version == version)
    {
        return Ok(Some(lane));
    }
    let Ok(version) = i64::try_from(version) else {
        return Ok(None);
    };
    Ok(db.query_row(
            "SELECT snapshot FROM planning_history
             WHERE project = ?1 AND kind = 'lane' AND id = ?2 AND json_extract(snapshot, '$.version') = ?3
             ORDER BY sequence DESC LIMIT 1",
            params![project, key, version],
            |row| decode(row, 0),
        ).optional()?)
}
