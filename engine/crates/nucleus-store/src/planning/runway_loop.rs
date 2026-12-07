//! Reconcile runway evidence and enqueue notices with the lane delivery outbox.

use std::collections::{BTreeMap, BTreeSet};

use nucleus_core::{Phase, Report};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use super::{
    Lane, LaneRecord, Plan, PlanRecord, RunwayGate, RunwayItem, RunwayItemKind, RunwayItemStatus,
    WaitTarget, WriteAt, decode,
    lane_tells::{SETTLE_MS, delay_lane_tell, retire_lane_tells, retire_pending_lane_tell},
    read,
    runway::{current_item, one_line, pass_gate, read_items},
    wait::{WaitObservation, peer_progress, task_evidence, timestamp},
};
use crate::{
    Store, StoreError, TaskRow, TellState, TellSubmission, read_task_row, tells::insert_tell_in_tx,
};

pub const RUNWAY_WAKEUP_PREFIX: &str = "lane-wakeup-runway-";
const RESPONSE_MS: i64 = 30 * 60 * 1_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunwayWakeup {
    pub id: String,
    pub created_at: i64,
    pub reminder_id: Option<String>,
    pub stalled: bool,
}

/// An unsettled lane wake, as attention listing shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingLaneWake {
    pub id: String,
    pub project: String,
    pub lane: String,
    pub created_at: i64,
    pub stalled: bool,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
struct Signal {
    // A gate pass stays observed after its notice stops being relevant.
    detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    actor: Option<String>,
    /// Scheduler observations are volatile. Retain one until the same task
    /// version is observed again or a newer task snapshot supersedes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observed_version: Option<i64>,
}

type Signals = BTreeMap<String, Signal>;

#[derive(Default)]
struct LaneLoop {
    signals: Signals,
    actor: Option<String>,
    acted_through: i64,
}

struct LinkedTask {
    row: TaskRow,
    admitted: i64,
    transition: i64,
    last_live: i64,
    actor: Option<String>,
}

impl Store {
    /// Reconcile active runways on startup, after changes, and at timer ticks.
    ///
    /// # Errors
    /// Returns an error if the lane evidence or delivery intent cannot be saved.
    pub fn reconcile_runways(
        &mut self,
        at_ms: u64,
        active_project: impl Fn(&str) -> bool,
        wait: impl Fn(&TaskRow) -> WaitObservation,
        resolve: impl Fn(&str) -> Option<WaitTarget>,
    ) -> Result<bool, StoreError> {
        let now = timestamp(at_ms)?;
        let lanes = {
            let mut query = self.connection.prepare_cached(
                "SELECT r.project_id,r.lane_key FROM lane_runways r
                 JOIN planning_lanes l ON l.project=r.project_id AND l.id=r.lane_key
                 WHERE r.mode='active' AND l.snapshot ->> '$.status'='open'",
            )?;
            query
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut changed = false;
        for (project, lane) in lanes
            .into_iter()
            .filter(|(project, _)| active_project(project))
        {
            let tx = self.write_transaction()?;
            changed |= reconcile(&tx, &project, &lane, now, &wait, &resolve)?;
            tx.commit()?;
        }
        Ok(changed)
    }

    /// Read references saved by the runway commands before evaluation.
    ///
    /// # Errors
    /// Returns an error if the stored gates cannot be read.
    pub fn runway_task_references(&self) -> Result<Vec<String>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT DISTINCT j.value ->> '$.reference' FROM lane_runway_items i
             JOIN lane_runways r USING(project_id,lane_key), json_each(i.definition, '$.targets') j
             WHERE r.mode='active' AND i.status<>'done' AND j.value ->> '$.type'='task_ref'",
        )?;
        Ok(query
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    /// Read open stalled lanes for project attention.
    ///
    /// # Errors
    /// Returns an error if the project's runway attention cannot be read.
    pub fn stalled_runway_count(&self, project: &str) -> Result<u32, StoreError> {
        Ok(self.connection.query_row(
            "SELECT count(*) FROM lane_runway_wakeups
             WHERE project_id=?1 AND settled_at IS NULL AND stalled=1",
            [project],
            |row| row.get(0),
        )?)
    }

    /// List the project's unsettled lane wakes, oldest first.
    ///
    /// # Errors
    /// Returns an error if the wakeup rows cannot be read.
    pub fn pending_lane_wakeups(&self, project: &str) -> Result<Vec<PendingLaneWake>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT id,project_id,lane_key,created_at,stalled FROM lane_runway_wakeups
             WHERE project_id=?1 AND settled_at IS NULL ORDER BY created_at,rowid",
        )?;
        let rows = query.query_map([project], |row| {
            Ok(PendingLaneWake {
                id: row.get(0)?,
                project: row.get(1)?,
                lane: row.get(2)?,
                created_at: row.get(3)?,
                stalled: row.get::<_, i64>(4)? != 0,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Recheck runway evidence and the recipient before handing a notice to T3.
    ///
    /// # Errors
    /// Returns an error if the wakeup cannot be read, reconciled or saved.
    pub fn prepare_runway_tell(
        &mut self,
        id: &str,
        recipient: Option<&str>,
        now: i64,
        wait: impl Fn(&TaskRow) -> WaitObservation,
        resolve: impl Fn(&str) -> Option<WaitTarget>,
    ) -> Result<Option<String>, StoreError> {
        let tx = self.write_transaction()?;
        let pending = tx
            .query_row(
                "SELECT w.project_id,w.lane_key,d.sender,d.retry_at,w.id
             FROM project_tell_deliveries d JOIN lane_wakeup_deliveries v USING(id)
             JOIN lane_runway_wakeups w ON w.id=v.id OR w.reminder_id=v.id
             WHERE d.id=?1 AND v.settled_at IS NULL AND d.state=json_quote('Pending')",
                [id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((project, lane, sender, due, original)) = pending else {
            retire_pending_lane_tell(&tx, id)?;
            tx.commit()?;
            return Ok(None);
        };
        // A concurrent wave, pause, acknowledgement or recovery may have made
        // the planned delivery obsolete before the host accepts it.
        reconcile(&tx, &project, &lane, now, &wait, &resolve)?;
        let eligible =
            delivery_state(&tx, id)?.is_some_and(|state| matches!(state, TellState::Pending));
        let text = if !eligible || now < due {
            None
        } else if recipient == Some(sender.as_str()) {
            settle_lane(&tx, &project, &lane, now)?;
            None
        } else {
            let text = digest(&tx, &project, &lane, &original, original != id)?;
            if recipient.is_some() && original == id {
                tx.execute(
                    "UPDATE lane_runway_wakeups SET sent_through=?2 WHERE id=?1",
                    params![id, event_tip(&tx)?],
                )?;
            }
            Some(text)
        };
        tx.commit()?;
        Ok(text)
    }
}

pub(super) fn read_wakeup(
    db: &Connection,
    project: &str,
    lane: &str,
) -> Result<Option<RunwayWakeup>, StoreError> {
    Ok(db
        .query_row(
            "SELECT id,created_at,reminder_id,stalled FROM lane_runway_wakeups
         WHERE project_id=?1 AND lane_key=?2 AND settled_at IS NULL",
            params![project, lane],
            |row| {
                Ok(RunwayWakeup {
                    id: row.get(0)?,
                    created_at: row.get(1)?,
                    reminder_id: row.get(2)?,
                    stalled: row.get(3)?,
                })
            },
        )
        .optional()?)
}

fn read_loop(db: &Connection, project: &str, lane: &str) -> Result<LaneLoop, StoreError> {
    Ok(db.query_row(
        "SELECT signals,actor,acted_through FROM lane_runway_loop WHERE project_id=?1 AND lane_key=?2",
        params![project, lane],
        |row| Ok(LaneLoop { signals: decode(row, 0)?, actor: row.get(1)?, acted_through: row.get(2)? }),
    ).optional()?.unwrap_or_default())
}

fn event_tip(db: &Connection) -> Result<i64, StoreError> {
    Ok(
        db.query_row("SELECT coalesce(max(sequence),0) FROM events", [], |row| {
            row.get(0)
        })?,
    )
}

pub(crate) fn lane_acted(
    db: &Connection,
    project: &str,
    lane: &str,
    actor: &str,
    now: i64,
) -> Result<(), StoreError> {
    db.execute(
        "INSERT INTO lane_runway_loop(project_id,lane_key,actor,acted_through)
         SELECT project_id,lane_key,?3,(SELECT coalesce(max(sequence),0) FROM events)
         FROM lane_runways WHERE project_id=?1 AND lane_key=?2
         ON CONFLICT(project_id,lane_key) DO UPDATE SET actor=excluded.actor,acted_through=excluded.acted_through",
        params![project, lane, actor],
    )?;
    settle_lane(db, project, lane, now)?;
    Ok(())
}

pub(super) fn settle_lane(
    db: &Connection,
    project: &str,
    lane: &str,
    now: i64,
) -> Result<bool, StoreError> {
    let changed = db.execute(
        "UPDATE lane_runway_wakeups SET settled_at=?3 WHERE project_id=?1 AND lane_key=?2 AND settled_at IS NULL",
        params![project, lane, now],
    )? != 0;
    if changed {
        retire_lane_tells(db, project, lane)?;
    }
    Ok(changed)
}

impl Store {
    /// Acknowledge handling of a lane wake without granting execution authority.
    ///
    /// # Errors
    /// Returns an error if the wake is unknown in the caller's project.
    pub fn acknowledge_lane_wakeup(
        &mut self,
        project: &str,
        id: &str,
        stamp: WriteAt<'_>,
    ) -> Result<(), StoreError> {
        let tx = self.write_transaction()?;
        let now = timestamp(stamp.at_ms)?;
        if !acknowledge(&tx, project, id, stamp.actor, now)? {
            return Err(StoreError::PlanningMissing);
        }
        tx.commit()?;
        Ok(())
    }
}

pub(super) fn acknowledge(
    db: &Connection,
    project: &str,
    id: &str,
    actor: &str,
    now: i64,
) -> Result<bool, StoreError> {
    let lane: Option<String> = db.query_row(
        "SELECT lane_key FROM lane_runway_wakeups WHERE project_id=?1 AND (id=?2 OR reminder_id=?2)",
        params![project, id],
        |row| row.get(0),
    ).optional()?;
    let Some(lane) = lane else { return Ok(false) };
    db.execute(
        "UPDATE lane_runway_wakeups SET settled_at=coalesce(settled_at,?2), acknowledged_by=coalesce(acknowledged_by,?4)
         WHERE project_id=?3 AND (id=?1 OR reminder_id=?1)",
        params![id, now, project, actor],
    )?;
    retire_lane_tells(db, project, &lane)?;
    Ok(true)
}

fn linked_tasks(db: &Connection, project: &str, lane: &str) -> Result<Vec<LinkedTask>, StoreError> {
    let mut query = db.prepare_cached(
        "WITH linked AS (
           SELECT l.task_id,
             (SELECT min(e.sequence) FROM events e WHERE e.task_id=l.task_id) AS admitted,
             (SELECT max(e.sequence) FROM events e WHERE e.task_id=l.task_id AND e.kind='phase_transition') AS transition,
             (SELECT max(e.sequence) FROM events e WHERE e.task_id=l.task_id AND e.kind='phase_transition'
                AND CASE WHEN json_valid(e.detail) THEN e.detail ->> '$.to' END IN ('queued','working','reviewing','merging')) AS last_live
           FROM task_runway_links l WHERE l.project_id=?1 AND l.lane_key=?2)
         SELECT task_id,coalesce(admitted,0),coalesce(transition,0),coalesce(last_live,0),
           (SELECT CASE WHEN json_valid(e.detail) THEN coalesce(
                e.detail ->> '$.runwayActor', e.detail ->> '$.authority.planner.actor',
                e.detail ->> '$.acceptance.owner.authority.planner.actor') END
              FROM events e WHERE e.task_id=linked.task_id AND e.sequence<linked.transition
              ORDER BY e.sequence DESC LIMIT 1)
         FROM linked ORDER BY admitted,task_id",
    )?;
    let mut linked = Vec::new();
    let mut rows = query.query(params![project, lane])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        if let Some(task) = read_task_row(db, &id)? {
            linked.push(LinkedTask {
                row: task,
                admitted: row.get(1)?,
                transition: row.get(2)?,
                last_live: row.get(3)?,
                actor: row.get(4)?,
            });
        }
    }
    Ok(linked)
}

fn task_signals(
    db: &Connection,
    tasks: &[LinkedTask],
    prior: &Signals,
    wait: &impl Fn(&TaskRow) -> WaitObservation,
) -> Result<Signals, StoreError> {
    let mut signals = Signals::new();
    for linked in tasks {
        let row = &linked.row;
        if row.task.phase() == Phase::Done {
            continue;
        }
        let prefix = format!("task/{}/{}/", row.task.identity().id, linked.transition);
        let observed = wait(row);
        if matches!(observed, WaitObservation::Unobserved)
            && let Some((key, old)) = prior.range(prefix.clone()..).next()
            && key.starts_with(&prefix)
            && old.observed_version == Some(row.version)
        {
            signals.insert(key.clone(), old.clone());
            continue;
        }
        let (state, reason, _) = task_evidence(db, row, &|_| observed.clone())?;
        let (state, reason) = if row.task.question().is_some() {
            (
                "question".into(),
                Some("The task needs a planner answer in Next.".into()),
            )
        } else if row.task.phase() == Phase::ReportReady {
            (
                "report_ready".into(),
                Some("The report is ready for planner acceptance.".into()),
            )
        } else {
            (state, reason)
        };
        if let Some(reason) = reason {
            signals.insert(
                format!("{prefix}{state}"),
                Signal {
                    detail: Some(format!(
                        "{} · {state} · {}",
                        row.reference(),
                        outcome_excerpt(&reason).unwrap_or_default()
                    )),
                    actor: linked.actor.clone(),
                    observed_version: matches!(observed, WaitObservation::Blocked { .. })
                        .then_some(row.version),
                },
            );
        }
    }
    Ok(signals)
}

fn wait_gate_signals(
    db: &Connection,
    gate: &RunwayItem,
    targets: &[WaitTarget],
    signals: &mut Signals,
    resolve: &impl Fn(&str) -> Option<WaitTarget>,
) -> Result<bool, StoreError> {
    let mut all_done = true;
    for target in targets {
        let resolved;
        let target = if let WaitTarget::TaskRef { reference } = target {
            resolved = resolve(reference);
            let Some(target) = resolved.as_ref() else {
                all_done = false;
                continue;
            };
            target
        } else {
            target
        };
        let progress = peer_progress(db, target)?;
        all_done &= progress.state == "done";
        if matches!(
            progress.state.as_str(),
            "failed" | "cancelled" | "parked" | "dropped"
        ) {
            let reference = progress
                .task_reference
                .or_else(|| match target {
                    WaitTarget::Lead {
                        project_id,
                        lead_id,
                    } => Some(format!("{project_id}/{lead_id}")),
                    WaitTarget::Task { task_id, .. } => Some(task_id.clone()),
                    WaitTarget::TaskRef { .. } => None,
                })
                .unwrap_or_default();
            signals.insert(
                format!("gate/{}/{reference}/{}", gate.id, progress.state),
                Signal {
                    detail: Some(format!(
                        "Wait gate {} · {reference} · {}",
                        excerpt(&gate.definition.title),
                        progress.state
                    )),
                    actor: None,
                    observed_version: None,
                },
            );
        }
    }
    Ok(all_done)
}

fn reconcile(
    tx: &Transaction<'_>,
    project: &str,
    lane: &str,
    now: i64,
    wait: &impl Fn(&TaskRow) -> WaitObservation,
    resolve: &impl Fn(&str) -> Option<WaitTarget>,
) -> Result<bool, StoreError> {
    let active: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM lane_runways r
         JOIN planning_lanes l ON l.project=r.project_id AND l.id=r.lane_key
         WHERE r.project_id=?1 AND r.lane_key=?2 AND r.mode='active' AND l.snapshot ->> '$.status'='open')",
        params![project, lane], |row| row.get(0),
    )?;
    if !active {
        return settle_lane(tx, project, lane, now);
    }
    let before = read_loop(tx, project, lane)?;
    let tasks = linked_tasks(tx, project, lane)?;
    let live = tasks.iter().any(|task| {
        matches!(
            task.row.task.phase(),
            Phase::Queued | Phase::Working | Phase::Reviewing | Phase::Merging
        )
    });
    let mut signals = task_signals(tx, &tasks, &before.signals, wait)?;
    let (items, passed) = advance_wait_gates(tx, project, lane, &mut signals, resolve)?;
    let current = current_item(&items);
    let latest = tasks
        .iter()
        .max_by_key(|task| task.admitted.max(task.transition));
    let actor = if passed {
        None
    } else if latest.is_none_or(|task| task.admitted.max(task.transition) <= before.acted_through) {
        before.actor.clone()
    } else {
        latest.and_then(|task| task.actor.clone())
    };
    if current.is_none() {
        let last = items.last().map_or("", |item| item.id.as_str());
        signals.insert(
            format!("drained/{last}"),
            Signal {
                detail: Some("The runway has drained. Extend it or close the lane.".into()),
                actor: actor.clone(),
                observed_version: None,
            },
        );
    }
    if !live
        && let Some(phase) =
            current.filter(|item| matches!(item.definition.kind, RunwayItemKind::Phase { .. }))
    {
        let wave = tasks
            .iter()
            .map(|task| task.admitted.max(task.last_live))
            .max()
            .unwrap_or(0);
        signals.insert(
            format!("idle/{}/{wave}", phase.id),
            Signal {
                detail: Some("The lane has no live tasks.".into()),
                actor: actor.clone(),
                observed_version: None,
            },
        );
    }
    if let Some(gate) = items
        .iter()
        .rev()
        .find(|item| item.status == RunwayItemStatus::Done)
        .filter(|item| matches!(item.definition.kind, RunwayItemKind::Gate { .. }))
    {
        let key = format!("passed/{}", gate.id);
        // Retain known passes across waves and record new passes once idle.
        if let Some(mut signal) = before.signals.get(&key).cloned().or_else(|| {
            (!live).then(|| Signal {
                detail: Some(format!("Passed gate {}.", excerpt(&gate.definition.title))),
                actor,
                observed_version: None,
            })
        }) {
            if live {
                signal.detail = None;
            }
            signals.insert(key, signal);
        }
    }
    let fresh: Vec<_> = signals
        .iter()
        .filter(|(key, signal)| signal.detail.is_some() && !before.signals.contains_key(*key))
        .map(|(key, _)| key.clone())
        .collect();
    if before.signals != signals {
        save_signals(tx, project, lane, &signals)?;
    }
    if !fresh.is_empty() {
        record_wake(tx, project, lane, now, &signals, fresh)?;
        return Ok(true);
    }
    Ok(refresh_wake(tx, project, lane, now, &signals)? || passed)
}

fn advance_wait_gates(
    db: &Connection,
    project: &str,
    lane: &str,
    signals: &mut Signals,
    resolve: &impl Fn(&str) -> Option<WaitTarget>,
) -> Result<(Vec<RunwayItem>, bool), StoreError> {
    let mut passed = false;
    loop {
        let items = read_items(db, project, lane)?;
        let Some(item) = current_item(&items) else {
            return Ok((items, passed));
        };
        let RunwayItemKind::Gate {
            gate: RunwayGate::Wait { targets },
        } = &item.definition.kind
        else {
            return Ok((items, passed));
        };
        if !wait_gate_signals(db, item, targets, signals, resolve)? {
            return Ok((items, passed));
        }
        pass_gate(db, project, lane, item)?;
        passed = true;
    }
}

fn save_signals(
    db: &Connection,
    project: &str,
    lane: &str,
    signals: &Signals,
) -> Result<(), StoreError> {
    db.execute(
        "INSERT INTO lane_runway_loop(project_id,lane_key,signals) VALUES (?1,?2,?3)
         ON CONFLICT(project_id,lane_key) DO UPDATE SET signals=excluded.signals",
        params![project, lane, serde_json::to_string(signals)?],
    )?;
    Ok(())
}

fn record_wake(
    tx: &Transaction<'_>,
    project: &str,
    lane: &str,
    now: i64,
    signals: &Signals,
    mut fresh: Vec<String>,
) -> Result<(), StoreError> {
    let open = read_wakeup(tx, project, lane)?;
    let stalled = open.as_ref().is_some_and(|wake| wake.stalled);
    if let Some(open) = open {
        // Coalesce a newer cause with any causes from the unsent notice that
        // still apply. Delivered causes already have their own receipt.
        if delivery_state(tx, &open.id)?.is_some_and(|state| matches!(state, TellState::Pending)) {
            let previous: Vec<String> = tx.query_row(
                "SELECT signals FROM lane_runway_wakeups WHERE id=?1",
                [&open.id],
                |row| decode(row, 0),
            )?;
            fresh.extend(previous.into_iter().filter(|key| {
                signals
                    .get(key)
                    .is_some_and(|signal| signal.detail.is_some())
            }));
            fresh.sort_unstable();
            fresh.dedup();
        }
        settle_lane(tx, project, lane, now)?;
    }
    let actor = signals[&fresh[0]]
        .actor
        .as_deref()
        .filter(|actor| {
            fresh
                .iter()
                .all(|key| signals[key].actor.as_deref() == Some(*actor))
        })
        .unwrap_or_default();
    let id = wake_id();
    tx.execute(
        "UPDATE lane_runway_wakeups SET settled_at=?3 WHERE project_id=?1 AND lane_key=?2 AND settled_at IS NULL",
        params![project, lane, now],
    )?;
    retire_lane_tells(tx, project, lane)?;
    tx.execute(
        "INSERT INTO lane_runway_wakeups(id,project_id,lane_key,created_at,signals,stalled) VALUES (?1,?2,?3,?4,?5,?6)",
        params![id, project, lane, now, serde_json::to_string(&fresh)?, stalled],
    )?;
    enqueue(tx, project, &id, actor, now)
}

fn wake_id() -> String {
    format!("{RUNWAY_WAKEUP_PREFIX}{}", uuid::Uuid::new_v4())
}

fn enqueue(
    tx: &Transaction<'_>,
    project: &str,
    id: &str,
    actor: &str,
    now: i64,
) -> Result<(), StoreError> {
    insert_tell_in_tx(
        tx,
        project,
        &TellSubmission {
            key: id,
            sender: actor,
            direct: None,
            from_project: project,
            text: "Lane runway update",
            recorded_at: now,
            no_live_planners: &[],
        },
        id,
    )?;
    delay_lane_tell(tx, id, now.saturating_add(SETTLE_MS))
}

fn delivery_state(db: &Connection, id: &str) -> Result<Option<TellState>, StoreError> {
    Ok(db
        .query_row(
            "SELECT state FROM project_tell_deliveries WHERE id=?1",
            [id],
            |row| decode(row, 0),
        )
        .optional()?)
}

fn refresh_wake(
    tx: &Transaction<'_>,
    project: &str,
    lane: &str,
    now: i64,
    signals: &Signals,
) -> Result<bool, StoreError> {
    let Some(wake) = read_wakeup(tx, project, lane)? else {
        return Ok(false);
    };
    let owed: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM json_each(w.signals) s, json_each(?2) o WHERE s.value=o.key AND o.value ->> '$.detail' IS NOT NULL)
         FROM lane_runway_wakeups w WHERE id=?1",
        params![wake.id, serde_json::to_string(signals)?],
        |row| row.get(0),
    )?;
    if wake.stalled {
        if !owed {
            retire_pending_lane_tell(tx, &wake.id)?;
        }
        return Ok(false);
    }
    if !owed {
        return settle_lane(tx, project, lane, now);
    }
    let delivery = wake.reminder_id.as_deref().unwrap_or(&wake.id);
    let Some(TellState::Delivered { at_ms, .. }) = delivery_state(tx, delivery)? else {
        return Ok(false);
    };
    if now < at_ms.saturating_add(RESPONSE_MS) {
        return Ok(false);
    }
    if wake.reminder_id.is_some() {
        tx.execute(
            "UPDATE lane_runway_wakeups SET stalled=1 WHERE id=?1",
            [&wake.id],
        )?;
    } else {
        let reminder = wake_id();
        tx.execute(
            "UPDATE lane_runway_wakeups SET reminder_id=?2 WHERE id=?1",
            params![wake.id, reminder],
        )?;
        enqueue(tx, project, &reminder, "", now)?;
    }
    Ok(true)
}

fn sent_boundaries(db: &Connection, project: &str, lane: &str) -> Result<Vec<i64>, StoreError> {
    let mut query = db.prepare_cached(
        "SELECT w.sent_through FROM lane_runway_wakeups w JOIN project_tell_deliveries d USING(id)
         WHERE w.project_id=?1 AND w.lane_key=?2 AND w.sent_through IS NOT NULL
         AND (json_type(d.state,'$.Accepted') IS NOT NULL OR json_type(d.state,'$.Delivered') IS NOT NULL)
         ORDER BY w.sent_through",
    )?;
    Ok(query
        .query_map(params![project, lane], |row| row.get(0))?
        .collect::<Result<_, _>>()?)
}

pub(super) fn churn(
    db: &Connection,
    project: &str,
    lane: &str,
    phase: &str,
) -> Result<bool, StoreError> {
    let mut query = db.prepare_cached(
        "SELECT coalesce((SELECT min(sequence) FROM events WHERE task_id=l.task_id),0)
         FROM task_runway_links l WHERE l.project_id=?1 AND l.lane_key=?2 AND l.phase_id=?3",
    )?;
    let admissions: Vec<i64> = query
        .query_map(params![project, lane, phase], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    if admissions.len() >= 8 {
        return Ok(true);
    }
    let boundaries = sent_boundaries(db, project, lane)?;
    let waves: BTreeSet<_> = admissions
        .into_iter()
        .map(|admission| boundaries.partition_point(|&boundary| boundary < admission))
        .collect();
    Ok(waves.len() >= 4)
}

fn excerpt(text: &str) -> String {
    let line = one_line(text);
    if let Some((end, _)) = line.char_indices().nth(200) {
        format!("{}…", &line[..end])
    } else {
        line
    }
}

fn outcome_excerpt(text: &str) -> Option<String> {
    text.lines()
        .find(|line| !line.trim().is_empty())
        .map(excerpt)
}

fn digest(
    db: &Connection,
    project: &str,
    lane: &str,
    id: &str,
    reminder: bool,
) -> Result<String, StoreError> {
    let record = read::<Lane>(db, LaneRecord, project, lane)?.ok_or(StoreError::PlanningMissing)?;
    let plan = read::<Plan>(db, PlanRecord, project, project)?.unwrap_or_default();
    let done_when = plan
        .lanes
        .iter()
        .find(|step| step.key == lane && !step.done_when.trim().is_empty())
        .map_or(record.document.aim.as_str(), |step| step.done_when.as_str());
    let items = read_items(db, project, lane)?;
    let current = current_item(&items);
    let before: Signals = read_loop(db, project, lane)?.signals;
    let (mut keys, sent): (Vec<String>, Option<i64>) = db.query_row(
        "SELECT signals,sent_through FROM lane_runway_wakeups WHERE id=?1",
        [id],
        |row| Ok((decode(row, 0)?, row.get(1)?)),
    )?;
    let mut lines = vec![
        format!(
            "Lane {} ({project}/{lane})",
            excerpt(&record.document.title)
        ),
        format!("Done when {}", excerpt(done_when)),
    ];
    if let Some(item) = current {
        lines.push(match &item.definition.kind {
            RunwayItemKind::Phase { intent } => format!(
                "Current phase · {} · {}",
                excerpt(&item.definition.title),
                excerpt(intent)
            ),
            RunwayItemKind::Gate { .. } => {
                format!("Current gate · {}", excerpt(&item.definition.title))
            }
        });
    }
    let previous = db.query_row(
        "SELECT coalesce(max(w.sent_through),0) FROM lane_runway_wakeups w
         JOIN project_tell_deliveries d USING(id)
         WHERE w.project_id=?1 AND w.lane_key=?2 AND w.rowid<(SELECT rowid FROM lane_runway_wakeups WHERE id=?3)
         AND (json_type(d.state,'$.Accepted') IS NOT NULL OR json_type(d.state,'$.Delivered') IS NOT NULL)",
        params![project, lane, id], |row| row.get::<_, i64>(0),
    )?;
    let mut outcomes = Vec::new();
    for task in linked_tasks(db, project, lane)? {
        if task.transition > previous
            && (!reminder || sent.is_none_or(|end| task.transition <= end))
            && let Some(outcome) = finished_line(db, &task.row)?
        {
            let prefix = format!("task/{}/{}/", task.row.task.identity().id, task.transition);
            keys.retain(|key| !key.starts_with(&prefix));
            outcomes.push(outcome);
        }
    }
    lines.extend(
        keys.iter()
            .filter_map(|key| before.get(key)?.detail.clone()),
    );
    lines.extend(outcomes);
    let next: Vec<_> = items
        .iter()
        .filter(|item| item.status == RunwayItemStatus::Pending)
        .take(3)
        .map(|item| excerpt(&item.definition.title))
        .collect();
    lines.push(format!(
        "Next up · {}",
        if next.is_empty() {
            "none".into()
        } else {
            next.join(" → ")
        }
    ));
    if let Some(phase) =
        current.filter(|item| matches!(item.definition.kind, RunwayItemKind::Phase { .. }))
        && churn(db, project, lane, &phase.id)?
    {
        lines
            .push("Churn flagged · this phase has used at least eight tasks or four waves.".into());
    }
    if keys.iter().any(|key| key.starts_with("drained/"))
        && let Some(line) = super::milestone_barrier::drained_member_line(db, project, lane)?
    {
        lines.push(line);
    }
    let commands = match current.map(|item| &item.definition.kind) {
        None => "lane.runway.set · lane.status done",
        Some(RunwayItemKind::Gate { .. }) => {
            "lane.runway.get · lane.runway.set · lane.pause · lane.resume"
        }
        Some(RunwayItemKind::Phase { .. }) => {
            "task.add --lane · lane.phase.done · lane.runway.set · lane.pause · lane.status done"
        }
    };
    lines.push(format!(
        "Commands · {commands} · lane.wakeup.acknowledge {id}"
    ));
    Ok(lines.join("\n"))
}

fn finished_line(db: &Connection, row: &TaskRow) -> Result<Option<String>, StoreError> {
    let task = &row.task;
    let state = match task.phase() {
        Phase::Done => "done",
        Phase::Closing => "closing",
        Phase::Cancelled => "cancelled",
        Phase::Error => "failed",
        Phase::Blocked => "blocked",
        Phase::ReportReady => "report ready",
        _ => return Ok(None),
    };
    let summary = task
        .report_task()
        .and_then(|report| {
            report
                .delivery
                .as_ref()
                .map(|delivery| delivery.summary.as_str())
                .or(report.failure.as_deref())
        })
        .or_else(|| match task.run().and_then(nucleus_core::Run::report) {
            Some(Report::Blocked(report) | Report::Error(report)) => Some(report.summary.as_str()),
            _ => None,
        });
    let recorded: Option<String> = if summary.is_none() {
        db.query_row(
            "WITH records AS (
               SELECT sequence,kind,CASE WHEN json_valid(detail) THEN detail END AS detail
               FROM events WHERE task_id=?1 AND kind IN ('reported','done_without_pr')
             ), summaries AS (
               SELECT sequence, coalesce(e.detail ->> '$.workerSummary', r.value ->> '$.outcome.summary',
                      CASE WHEN e.kind='done_without_pr' THEN e.detail ->> '$.reason' END) AS summary
               FROM records e LEFT JOIN json_each(e.detail,'$.presentation') r ON r.value ->> '$.outcome.kind'='work'
             ) SELECT summary FROM summaries WHERE summary IS NOT NULL ORDER BY sequence DESC LIMIT 1",
            [&task.identity().id], |result| result.get(0),
        ).optional()?
    } else {
        None
    };
    let summary = summary.or(recorded.as_deref()).and_then(outcome_excerpt);
    let pr = task.pull_request().map_or("", |pr| pr.url.as_str());
    Ok(Some(
        [
            row.reference().as_ref(),
            state,
            pr,
            summary.as_deref().unwrap_or("Outcome recorded in Next."),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · "),
    ))
}
