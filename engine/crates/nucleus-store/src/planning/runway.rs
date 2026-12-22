use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::{
    WriteAt, decode,
    runway_loop::{self, RunwayWakeup, lane_acted},
    wait::timestamp,
};
use crate::{Store, StoreError};

/// Guidance for clients submitting a retired runway gate.
pub const RETIRED_WAIT_GATE: &str =
    "Runway wait gates have been removed. Use queue.dependsOn on the downstream task.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunwayGate {
    UiCheck,
    Decision,
}

impl<'de> Deserialize<'de> for RunwayGate {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match String::deserialize(deserializer)?.as_str() {
            "ui_check" => Ok(Self::UiCheck),
            "decision" => Ok(Self::Decision),
            "wait" => Err(serde::de::Error::custom(RETIRED_WAIT_GATE)),
            other => Err(serde::de::Error::unknown_variant(
                other,
                &["ui_check", "decision"],
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunwayItemKind {
    Phase {
        intent: String,
    },
    Gate {
        #[serde(rename = "kind")]
        gate: RunwayGate,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunwayItemDefinition {
    pub title: String,
    #[serde(flatten)]
    pub kind: RunwayItemKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunwayItemInput {
    /// Omit the ID to add a new item. Supply it to keep an existing upcoming item.
    pub id: Option<String>,
    #[serde(flatten)]
    pub definition: RunwayItemDefinition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunwayItemStatus {
    Pending,
    Current,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunwayItem {
    pub id: String,
    pub position: i64,
    pub status: RunwayItemStatus,
    #[serde(flatten)]
    pub definition: RunwayItemDefinition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunwayState {
    None,
    Ready,
    Running,
    WaitingAtGate,
    Paused,
    Drained,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Ready,
    Active,
    Paused,
}

impl Mode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Active => "active",
            Self::Paused => "paused",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunwayEdit {
    pub actor: String,
    pub at_ms: i64,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relayed: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LaneRunway {
    pub state: RunwayState,
    pub items: Vec<RunwayItem>,
    pub history: Vec<RunwayEdit>,
    pub wakeup: Option<RunwayWakeup>,
    pub stalled: bool,
    pub churn: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRunwayLink {
    pub project_id: String,
    pub lane_key: String,
    /// A lane tag saved before a runway is active has no phase.
    pub phase_id: Option<String>,
}

/// Authority to pass an operator gate. A planner must carry the operator's words.
#[derive(Debug, Clone, Copy)]
pub enum RunwayResumeAuthority<'a> {
    Operator {
        relayed: Option<&'a str>,
        expected_gate_id: Option<&'a str>,
    },
    Planner {
        relayed: Option<&'a str>,
    },
}

impl Store {
    /// Read one consistent snapshot of a lane's runway and its edit history.
    ///
    /// # Errors
    /// Returns an error if the lane is missing or the runway cannot be read.
    pub fn lane_runway(&self, project: &str, lane: &str) -> Result<LaneRunway, StoreError> {
        let tx = self.connection.unchecked_transaction()?;
        let runway = read_runway(&tx, project, lane)?;
        tx.commit()?;
        Ok(runway)
    }

    /// Replace the part of the runway after the done items. Include the current
    /// item's ID as the first input to keep it, optionally with a new title or intent.
    ///
    /// # Errors
    /// Returns an error for invalid items, removal of a current phase with
    /// live tasks, or failure to commit the edit.
    pub fn replace_lane_runway(
        &mut self,
        project: &str,
        lane: &str,
        upcoming: &[RunwayItemInput],
        stamp: WriteAt<'_>,
    ) -> Result<LaneRunway, StoreError> {
        let tx = self.write_transaction()?;
        if replace_runway(&tx, project, lane, upcoming, stamp)? {
            super::milestone_qa::on_member_changed(&tx, project, lane, stamp)?;
        }
        lane_acted(&tx, project, lane, stamp.actor, timestamp(stamp.at_ms)?)?;
        let runway = read_runway(&tx, project, lane)?;
        tx.commit()?;
        Ok(runway)
    }

    /// Mark the current phase done and advance to the next phase or gate.
    ///
    /// # Errors
    /// Returns an error if there is no current phase or the update cannot commit.
    pub fn mark_current_runway_phase_done(
        &mut self,
        project: &str,
        lane: &str,
        stamp: WriteAt<'_>,
    ) -> Result<LaneRunway, StoreError> {
        let tx = self.write_transaction()?;
        let changed = tx.execute(
            "UPDATE lane_runway_items SET status='done'
             WHERE project_id=?1 AND lane_key=?2 AND status='current'
             AND definition ->> '$.type' = 'phase'",
            params![project, lane],
        )?;
        if changed != 1 {
            return Err(StoreError::RunwayRule("The runway has no current phase."));
        }
        start_next(&tx, project, lane)?;
        lane_acted(&tx, project, lane, stamp.actor, timestamp(stamp.at_ms)?)?;
        super::milestone_qa::on_member_changed(&tx, project, lane, stamp)?;
        let runway = read_runway(&tx, project, lane)?;
        tx.commit()?;
        Ok(runway)
    }

    /// Pause the runway, preserving its position.
    ///
    /// # Errors
    /// Returns an error if there is no runway or the pause cannot commit.
    pub fn pause_lane_runway(
        &mut self,
        project: &str,
        lane: &str,
        stamp: WriteAt<'_>,
    ) -> Result<LaneRunway, StoreError> {
        self.change_runway_mode(
            project,
            lane,
            Mode::Paused,
            &[Mode::Ready, Mode::Active],
            Some(stamp),
        )
    }

    /// Unpause the runway, bringing its first item current if it has yet to start.
    ///
    /// # Errors
    /// Returns an error if there is no paused or active runway, or the update cannot commit.
    pub fn unpause_lane_runway(
        &mut self,
        project: &str,
        lane: &str,
    ) -> Result<LaneRunway, StoreError> {
        self.change_runway_mode(project, lane, Mode::Active, &[Mode::Paused], None)
    }

    /// Activate a ready runway, including one that starts with a gate.
    ///
    /// # Errors
    /// Returns an error if the runway is absent or paused, or the activation cannot commit.
    pub fn activate_lane_runway(
        &mut self,
        project: &str,
        lane: &str,
    ) -> Result<LaneRunway, StoreError> {
        self.change_runway_mode(project, lane, Mode::Active, &[Mode::Ready], None)
    }

    fn change_runway_mode(
        &mut self,
        project: &str,
        lane: &str,
        target: Mode,
        allowed_from: &[Mode],
        stamp: Option<WriteAt<'_>>,
    ) -> Result<LaneRunway, StoreError> {
        let tx = self.write_transaction()?;
        let mode = read_mode(&tx, project, lane)?
            .ok_or(StoreError::RunwayRule("The lane has no runway."))?;
        if mode != target {
            if !allowed_from.contains(&mode) {
                return Err(StoreError::RunwayRule(
                    "The runway is in a different state.",
                ));
            }
            if mode == Mode::Ready && read_items(&tx, project, lane)?.is_empty() {
                return Err(StoreError::RunwayRule("The lane has no runway."));
            }
            set_mode(&tx, project, lane, target)?;
        }
        if let Some(stamp) = stamp {
            lane_acted(&tx, project, lane, stamp.actor, timestamp(stamp.at_ms)?)?;
        }
        let runway = read_runway(&tx, project, lane)?;
        tx.commit()?;
        Ok(runway)
    }

    /// Activate or unpause the runway. Passing a current operator gate records its relay.
    ///
    /// # Errors
    /// Returns an error if the runway is absent, a gate is held, or the update cannot commit.
    pub fn resume_lane_runway(
        &mut self,
        project: &str,
        lane: &str,
        authority: RunwayResumeAuthority<'_>,
        stamp: WriteAt<'_>,
    ) -> Result<LaneRunway, StoreError> {
        let tx = self.write_transaction()?;
        let mode = read_mode(&tx, project, lane)?;
        let items = read_items(&tx, project, lane)?;
        if let RunwayResumeAuthority::Operator {
            expected_gate_id: Some(expected),
            ..
        } = authority
        {
            let matches_gate = matches!(mode, Some(Mode::Active))
                && current_item(&items).is_some_and(|item| {
                    item.id == expected
                        && matches!(item.definition.kind, RunwayItemKind::Gate { .. })
                });
            if !matches_gate {
                return Err(StoreError::RunwayRule(
                    "The gate changed. Refresh the lane before resuming.",
                ));
            }
        }
        match mode {
            None => return Err(StoreError::RunwayRule("The lane has no runway.")),
            Some(Mode::Ready) if items.is_empty() => {
                return Err(StoreError::RunwayRule("The lane has no runway."));
            }
            Some(Mode::Ready | Mode::Paused) => set_mode(&tx, project, lane, Mode::Active)?,
            Some(Mode::Active) => {
                if let Some(item) = current_item(&items)
                    && matches!(item.definition.kind, RunwayItemKind::Gate { .. })
                {
                    let quote = match authority {
                        RunwayResumeAuthority::Operator { relayed, .. } => relayed,
                        RunwayResumeAuthority::Planner { relayed } => Some(
                            relayed
                                .filter(|quote| !quote.trim().is_empty())
                                .ok_or_else(|| gate_held(item))?,
                        ),
                    };
                    pass_gate(&tx, project, lane, item)?;
                    write_history(
                        &tx,
                        project,
                        lane,
                        stamp,
                        &format!("Passed gate {}", one_line(&item.definition.title)),
                        quote,
                    )?;
                    super::milestone_qa::on_member_changed(&tx, project, lane, stamp)?;
                }
            }
        }
        lane_acted(&tx, project, lane, stamp.actor, timestamp(stamp.at_ms)?)?;
        let runway = read_runway(&tx, project, lane)?;
        tx.commit()?;
        Ok(runway)
    }

    /// Read a task's lane and phase. Untagged tasks have no link.
    ///
    /// # Errors
    /// Returns an error if the link cannot be read.
    pub fn task_runway_link(&self, task_id: &str) -> Result<Option<TaskRunwayLink>, StoreError> {
        read_task_link(&self.connection, task_id)
    }

    /// Read task links for one project in a single query.
    ///
    /// # Errors
    /// Returns an error if the links cannot be read.
    pub fn project_runway_links(
        &self,
        project: &str,
    ) -> Result<Vec<(String, TaskRunwayLink)>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT task_id, lane_key, phase_id FROM task_runway_links WHERE project_id=?1 ORDER BY task_id",
        )?;
        Ok(query
            .query_map([project], |row| {
                Ok((
                    row.get(0)?,
                    TaskRunwayLink {
                        project_id: project.to_owned(),
                        lane_key: row.get(1)?,
                        phase_id: row.get(2)?,
                    },
                ))
            })?
            .collect::<Result<_, _>>()?)
    }

    /// Read only linked task snapshots visible in the board task listing.
    /// Unreadable snapshots and batch execution rows are omitted, as in `list`.
    ///
    /// # Errors
    /// Returns an error if the selected rows cannot be read.
    pub fn runway_task_rows(&self, ids: &[&str]) -> Result<Vec<crate::TaskRow>, StoreError> {
        let mut rows = Vec::new();
        for chunk in ids.chunks(crate::LISTED_ROWS_PER_QUERY) {
            let values = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let decoded = self.decode_listed(
                &format!(
                    "SELECT {}, version, {}, {}, {} FROM tasks
                     WHERE id IN ({values}) AND id NOT IN (SELECT execution_id FROM batch_executions)
                     ORDER BY id",
                    crate::TASK_COLUMNS, crate::PUBLIC_NUMBER, crate::PAPERCUT_TITLE, crate::BATCH_LIFECYCLE
                ),
                rusqlite::params_from_iter(chunk.iter().copied()),
            )?;
            rows.extend(decoded.readable);
        }
        Ok(rows)
    }

    /// Link a stored task to the lane's current active phase. A repeat for the
    /// same task and lane returns the original phase even after advancement.
    ///
    /// # Errors
    /// Returns an error for a missing task, a different existing lane link,
    /// an absent active phase, or a failed write.
    pub fn link_task_to_runway_phase(
        &mut self,
        project: &str,
        lane: &str,
        task_id: &str,
    ) -> Result<TaskRunwayLink, StoreError> {
        let tx = self.write_transaction()?;
        if let Some(link) = read_task_link(&tx, task_id)? {
            if link.project_id == project && link.lane_key == lane {
                return Ok(link);
            }
            return Err(StoreError::RunwayRule(
                "The task already belongs to another runway.",
            ));
        }
        let phase_id: String = tx.query_row(
            "SELECT i.id FROM lane_runway_items i JOIN lane_runways r USING(project_id,lane_key)
             WHERE i.project_id=?1 AND i.lane_key=?2 AND i.status='current' AND r.mode='active'
             AND i.definition ->> '$.type' = 'phase'",
            params![project, lane],
            |row| row.get(0),
        ).optional()?.ok_or(StoreError::RunwayRule("The runway has no active phase."))?;
        insert_task_link(&tx, task_id, project, lane, Some(&phase_id))?;
        tx.commit()?;
        Ok(TaskRunwayLink {
            project_id: project.into(),
            lane_key: lane.into(),
            phase_id: Some(phase_id),
        })
    }
}

pub(super) fn replace_runway(
    conn: &Connection,
    project: &str,
    lane: &str,
    upcoming: &[RunwayItemInput],
    stamp: WriteAt<'_>,
) -> Result<bool, StoreError> {
    let mode = read_mode(conn, project, lane)?;
    let items = read_items(conn, project, lane)?;
    let current = current_item(&items);
    validate_edit(conn, project, lane, &items, upcoming)?;
    conn.execute(
        "INSERT INTO lane_runways VALUES (?1,?2,'ready') ON CONFLICT DO NOTHING",
        params![project, lane],
    )?;
    let removed = conn.execute(
        "DELETE FROM lane_runway_items WHERE project_id=?1 AND lane_key=?2 AND status<>'done'",
        params![project, lane],
    )?;
    let first_position: i64 = conn.query_row(
        "SELECT coalesce(max(position)+1,0) FROM lane_runway_items
         WHERE project_id=?1 AND lane_key=?2",
        params![project, lane],
        |row| row.get(0),
    )?;
    for (position, input) in (first_position..).zip(upcoming) {
        let id = input
            .id
            .clone()
            .unwrap_or_else(|| format!("lr-{}", uuid::Uuid::new_v4()));
        conn.execute(
            "INSERT INTO lane_runway_items VALUES (?1,?2,?3,?4,?5,'pending')",
            params![
                project,
                lane,
                id,
                position,
                serde_json::to_string(&input.definition)?
            ],
        )?;
    }
    if mode == Some(Mode::Active) || current.is_some() {
        start_next(conn, project, lane)?;
    }
    let titles = upcoming
        .iter()
        .map(|item| one_line(&item.definition.title))
        .collect::<Vec<_>>();
    let summary = if titles.is_empty() {
        "Cleared the upcoming runway".to_owned()
    } else {
        format!("Set the upcoming runway to {}", titles.join(", "))
    };
    write_history(conn, project, lane, stamp, &summary, None)?;
    let was_drained = removed == 0;
    let is_drained = upcoming.is_empty();
    Ok(was_drained != is_drained)
}

pub(super) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn write_history(
    conn: &Connection,
    project: &str,
    lane: &str,
    stamp: WriteAt<'_>,
    summary: &str,
    relayed: Option<&str>,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO lane_runway_history(project_id,lane_key,actor,at_ms,summary,relayed)
         VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            project,
            lane,
            stamp.actor,
            i64::try_from(stamp.at_ms).unwrap_or(i64::MAX),
            summary,
            relayed,
        ],
    )?;
    Ok(())
}

pub(crate) fn admission_phase(
    conn: &Connection,
    project: &str,
    lane: &str,
) -> Result<Option<String>, StoreError> {
    let Some(mode) = read_mode(conn, project, lane)? else {
        return Ok(None);
    };
    let mut items = read_items(conn, project, lane)?;
    if mode == Mode::Ready {
        if items.is_empty() {
            return Ok(None);
        }
        set_mode(conn, project, lane, Mode::Active)?;
        items = read_items(conn, project, lane)?;
    }
    let current = current_item(&items).ok_or(StoreError::RunwayRule(
        "The runway has no current phase. Resume or extend it before adding tasks.",
    ))?;
    match &current.definition.kind {
        RunwayItemKind::Phase { .. } => Ok(Some(current.id.clone())),
        RunwayItemKind::Gate { .. } => Err(gate_held(current)),
    }
}

pub(crate) fn insert_task_link(
    conn: &Connection,
    task_id: &str,
    project: &str,
    lane: &str,
    phase: Option<&str>,
) -> Result<(), StoreError> {
    let inserted = conn.execute(
        "INSERT INTO task_runway_links(task_id,project_id,lane_key,phase_id)
         SELECT id,?2,?3,?4 FROM tasks WHERE id=?1",
        params![task_id, project, lane, phase],
    )?;
    if inserted != 1 {
        return Err(StoreError::PlanningMissing);
    }
    Ok(())
}

fn gate_held(item: &RunwayItem) -> StoreError {
    StoreError::RunwayGate {
        title: item.definition.title.clone(),
        action: "Pass the gate with lane.resume --relayed QUOTE.",
    }
}

fn set_mode(conn: &Connection, project: &str, lane: &str, mode: Mode) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE lane_runways SET mode=?3 WHERE project_id=?1 AND lane_key=?2",
        params![project, lane, mode.as_str()],
    )?;
    if mode == Mode::Active {
        // A resumed runway can reach a new idle barrier. Preserve the
        // observations of task blockers and passed gates.
        conn.execute(
            "UPDATE lane_runway_loop SET signals=(
               SELECT json_group_object(key,json(value)) FROM json_each(signals)
               WHERE key LIKE 'task/%' OR key LIKE 'passed/%')
             WHERE project_id=?1 AND lane_key=?2",
            params![project, lane],
        )?;
        start_next(conn, project, lane)?;
    }
    Ok(())
}

fn read_mode(conn: &Connection, project: &str, lane: &str) -> Result<Option<Mode>, StoreError> {
    conn.query_row(
        "SELECT json_quote(r.mode) FROM planning_lanes l
         LEFT JOIN lane_runways r ON r.project_id=l.project AND r.lane_key=l.id
         WHERE l.project=?1 AND l.id=?2",
        params![project, lane],
        |row| decode(row, 0),
    )
    .optional()?
    .ok_or(StoreError::PlanningMissing)
}

pub(super) fn read_items(
    conn: &Connection,
    project: &str,
    lane: &str,
) -> Result<Vec<RunwayItem>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id,position,json_quote(status),definition FROM lane_runway_items
         WHERE project_id=?1 AND lane_key=?2 ORDER BY position",
    )?;
    Ok(stmt
        .query_map(params![project, lane], |row| {
            Ok(RunwayItem {
                id: row.get(0)?,
                position: row.get(1)?,
                status: decode(row, 2)?,
                definition: decode(row, 3)?,
            })
        })?
        .collect::<Result<_, _>>()?)
}

pub(super) fn current_item(items: &[RunwayItem]) -> Option<&RunwayItem> {
    items
        .iter()
        .find(|item| item.status == RunwayItemStatus::Current)
}

fn read_runway(conn: &Connection, project: &str, lane: &str) -> Result<LaneRunway, StoreError> {
    let mode = read_mode(conn, project, lane)?;
    let items = read_items(conn, project, lane)?;
    let state = match mode {
        None => RunwayState::None,
        Some(Mode::Ready) if items.is_empty() => RunwayState::None,
        Some(Mode::Ready) => RunwayState::Ready,
        Some(Mode::Paused) => RunwayState::Paused,
        Some(Mode::Active) => match current_item(&items).map(|item| &item.definition.kind) {
            Some(RunwayItemKind::Phase { .. }) => RunwayState::Running,
            Some(RunwayItemKind::Gate { .. }) => RunwayState::WaitingAtGate,
            None => RunwayState::Drained,
        },
    };
    let mut stmt = conn.prepare_cached(
        "SELECT actor,at_ms,summary,relayed FROM lane_runway_history
         WHERE project_id=?1 AND lane_key=?2 ORDER BY id",
    )?;
    let history = stmt
        .query_map(params![project, lane], |row| {
            Ok(RunwayEdit {
                actor: row.get(0)?,
                at_ms: row.get(1)?,
                summary: row.get(2)?,
                relayed: row.get(3)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    let wakeup = runway_loop::read_wakeup(conn, project, lane)?;
    let stalled = wakeup.as_ref().is_some_and(|wake| wake.stalled);
    let churn = current_item(&items)
        .filter(|item| matches!(item.definition.kind, RunwayItemKind::Phase { .. }))
        .map(|item| runway_loop::churn(conn, project, lane, &item.id))
        .transpose()?
        .unwrap_or(false);
    Ok(LaneRunway {
        state,
        items,
        history,
        wakeup,
        stalled,
        churn,
    })
}

fn validate_edit(
    conn: &Connection,
    project: &str,
    lane: &str,
    items: &[RunwayItem],
    upcoming: &[RunwayItemInput],
) -> Result<(), StoreError> {
    let mut seen = HashSet::new();
    for (position, input) in upcoming.iter().enumerate() {
        let definition = &input.definition;
        if definition.title.trim().is_empty() {
            return Err(StoreError::PlanningInput(
                crate::planning::INVALID_PLANNING_INPUT,
            ));
        }
        if let Some(id) = &input.id {
            let old = items
                .iter()
                .find(|item| item.id == *id)
                .ok_or(StoreError::PlanningInput(
                    crate::planning::INVALID_PLANNING_INPUT,
                ))?;
            if !seen.insert(id) || old.status == RunwayItemStatus::Done {
                return Err(StoreError::PlanningInput(
                    crate::planning::INVALID_PLANNING_INPUT,
                ));
            }
            let stays_phase = matches!(
                (&old.definition.kind, &definition.kind),
                (RunwayItemKind::Phase { .. }, RunwayItemKind::Phase { .. })
            );
            if old.status == RunwayItemStatus::Current
                && (position != 0 || (!stays_phase && old.definition.kind != definition.kind))
            {
                return Err(StoreError::RunwayRule(
                    "The current item's order and kind must be preserved.",
                ));
            }
        }
    }
    let Some(current) = current_item(items).filter(|item| !seen.contains(&item.id)) else {
        return Ok(());
    };
    if matches!(current.definition.kind, RunwayItemKind::Gate { .. }) {
        return Err(gate_held(current));
    }
    if conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_runway_links l JOIN tasks t ON t.id=l.task_id
             WHERE l.project_id=?1 AND l.lane_key=?2 AND l.phase_id=?3
             AND t.phase NOT IN ('done','cancelled'))",
        params![project, lane, current.id],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(StoreError::RunwayRule(
            "The current phase still has live linked tasks.",
        ));
    }
    Ok(())
}

fn pass_gate(
    conn: &Connection,
    project: &str,
    lane: &str,
    item: &RunwayItem,
) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE lane_runway_items SET status='done' WHERE project_id=?1 AND lane_key=?2 AND id=?3",
        params![project, lane, item.id],
    )?;
    start_next(conn, project, lane)
}

pub(super) fn start_next(conn: &Connection, project: &str, lane: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE lane_runway_items SET status='current'
         WHERE project_id=?1 AND lane_key=?2 AND position=(
           SELECT min(position) FROM lane_runway_items WHERE project_id=?1 AND lane_key=?2 AND status='pending'
         ) AND NOT EXISTS(
           SELECT 1 FROM lane_runway_items WHERE project_id=?1 AND lane_key=?2 AND status='current'
         )",
        params![project, lane],
    )?;
    Ok(())
}

fn read_task_link(conn: &Connection, task_id: &str) -> Result<Option<TaskRunwayLink>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT project_id,lane_key,phase_id FROM task_runway_links WHERE task_id=?1",
            [task_id],
            |row| {
                Ok(TaskRunwayLink {
                    project_id: row.get(0)?,
                    lane_key: row.get(1)?,
                    phase_id: row.get(2)?,
                })
            },
        )
        .optional()?)
}

/// A task linked to a phase before this task's phase in the same lane runway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlierPhaseTask {
    pub task_id: String,
    /// The phase's position in its runway, so callers can group a phase's tasks.
    pub position: i64,
}

impl Store {
    /// Read the tasks linked to phases earlier in the same lane runway than
    /// `task_id`'s phase, nearest phase first. A task with no lane or no phase
    /// has none.
    ///
    /// # Errors
    /// Returns an error if the database cannot be read.
    pub fn earlier_phase_tasks(&self, task_id: &str) -> Result<Vec<EarlierPhaseTask>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT l.task_id, p.position
             FROM task_runway_links c
             JOIN lane_runway_items cp ON cp.project_id=c.project_id AND cp.lane_key=c.lane_key
                 AND cp.id=c.phase_id
             JOIN lane_runway_items p ON p.project_id=c.project_id AND p.lane_key=c.lane_key
                 AND p.position<cp.position AND p.definition ->> '$.type'='phase'
             JOIN task_runway_links l ON l.project_id=p.project_id AND l.lane_key=p.lane_key
                 AND l.phase_id=p.id
             WHERE c.task_id=?1
             ORDER BY p.position DESC, l.task_id",
        )?;
        Ok(query
            .query_map([task_id], |row| {
                Ok(EarlierPhaseTask {
                    task_id: row.get(0)?,
                    position: row.get(1)?,
                })
            })?
            .collect::<Result<_, _>>()?)
    }
}
