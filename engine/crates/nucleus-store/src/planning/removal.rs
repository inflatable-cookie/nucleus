use nucleus_core::Task;
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::settings_domains::{RemovedProject, RemovedRepository};
use crate::{
    BATCH_LIFECYCLE, PUBLIC_NUMBER, ProjectSettings, Projects, SettingsFile, SettingsSnapshot,
    StorageError, Store, StoreError, TASK_COLUMNS, decode_task, numbers,
};

#[cfg(test)]
mod tests;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRemoval {
    pub project: ProjectSettings,
    pub digest: String,
    pub tasks: Vec<RemovalTask>,
    pub checkout_cleanups: Vec<RemovalCleanup>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovalTask {
    pub task_id: String,
    pub version: i64,
    pub label: String,
}

/// The task and obligation a planner must settle before removal can proceed.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovalCleanup {
    task_id: String,
    obligation_id: i64,
    label: String,
}

/// Confirmed removal parameters bound to the durable removal receipt.
#[derive(Debug, Clone)]
pub struct ProjectRemovalConfirmation {
    pub digest: String,
    pub reason: String,
    /// Verified planner thread that confirmed a delegated removal, if not an operator.
    pub confirmed_by: Option<String>,
    pub removed_at_ms: u64,
}

impl Store {
    /// Preview open work and unresolved closeout cleanup against the current registry revision.
    ///
    /// # Errors
    /// Returns an error if the project is missing or the preview cannot be read.
    pub fn project_removal_preview(
        &self,
        settings: &SettingsFile,
        project: &str,
        live: impl Fn(&Task, Option<&std::path::Path>) -> bool,
    ) -> Result<ProjectRemoval, StoreError> {
        let tx = self.connection.unchecked_transaction()?;
        preview(&tx, &settings.read()?, project, &live)
    }

    /// Recheck blockers and confirmation in the planning deletion transaction.
    ///
    /// # Errors
    /// Returns a conflict when confirmation is stale, tasks are open or cleanup
    /// is unresolved, or an error if storage cannot publish the removal.
    pub fn remove_project(
        &mut self,
        settings: &SettingsFile,
        project: &str,
        confirmation: ProjectRemovalConfirmation,
        live: impl Fn(&Task, Option<&std::path::Path>) -> bool,
    ) -> Result<(SettingsSnapshot<Projects>, RemovedProject), StoreError> {
        let ProjectRemovalConfirmation {
            digest,
            reason,
            confirmed_by,
            removed_at_ms,
        } = confirmation;
        let tx = self.write_transaction()?;
        let current = settings.read::<Projects>()?;
        let previous = current.value.removed.get(project);
        if let Some(removed) = previous.filter(|removed| removed.digest == digest) {
            if removed.reason != reason || removed.confirmed_by != confirmed_by {
                return Err(StorageError::SettingsConflict.into());
            }
            let receipt = removed.clone();
            if !receipt.cleanup_pending {
                return Ok((current, receipt));
            }
            clear_removed_project(&tx, project, &receipt)?;
            tx.commit()?;
            self.plan_steps.get_mut().remove(project);
            let saved = publish_cleanup(settings, &current.revision, [project])?;
            return Ok((saved, receipt));
        }
        if previous.is_some() && !current.value.projects.contains_key(project) {
            return Err(StorageError::SettingsConflict.into());
        }
        let confirmed = preview(&tx, &current, project, &live)?;
        if !confirmed.tasks.is_empty() {
            return Err(StoreError::PlanningConflict);
        }
        if !confirmed.checkout_cleanups.is_empty() {
            return Err(StoreError::ProjectCleanupPending);
        }
        if confirmed.digest != digest {
            return Err(StorageError::SettingsConflict.into());
        }
        let mut blocked_origins = previous
            .map(|removed| removed.blocked_origins.clone())
            .unwrap_or_default();
        blocked_origins.extend(
            confirmed
                .project
                .repositories
                .iter()
                .map(|repo| repo.origin.to_ascii_lowercase()),
        );
        let receipt = RemovedProject {
            cleanup_pending: true,
            blocked_origins,
            repositories: confirmed
                .project
                .repositories
                .into_iter()
                .map(|repo| RemovedRepository {
                    origin: repo.origin,
                    path: repo.path,
                })
                .collect(),
            digest,
            reason,
            removed_at_ms,
            confirmed_by,
        };
        clear_removed_project(&tx, project, &receipt)?;
        let (saved, _) = settings.edit(&current.revision, |registry: &mut Projects| {
            registry
                .projects
                .remove(project)
                .ok_or(StorageError::SettingsConflict)?;
            registry.removed.insert(project.into(), receipt.clone());
            Ok(())
        })?;
        // The registry commits first, so a restart can finish the SQLite deletion.
        tx.commit()?;
        self.plan_steps.get_mut().remove(project);
        let saved = publish_cleanup(settings, &saved.revision, [project])?;
        Ok((saved, receipt))
    }

    /// Finish deletion when the registry published before `SQLite` could commit.
    ///
    /// # Errors
    /// Returns an error if planning cleanup cannot commit.
    pub fn clean_removed_projects(
        &mut self,
        settings: &SettingsFile,
    ) -> Result<SettingsSnapshot<Projects>, StoreError> {
        let current = settings.read::<Projects>()?;
        if !current.value.has_pending_removals() {
            return Ok(current);
        }
        let tx = self.write_transaction()?;
        let mut cleaned = Vec::new();
        for (project, removed) in &current.value.removed {
            if removed.cleanup_pending {
                clear_removed_project(&tx, project, removed)?;
                cleaned.push(project.as_str());
            }
        }
        tx.commit()?;
        for project in &cleaned {
            self.plan_steps.get_mut().remove(*project);
        }
        publish_cleanup(settings, &current.revision, cleaned)
    }

    /// Check whether a task belongs to a removed project incarnation.
    ///
    /// # Errors
    /// Returns an error if the task journal cannot be read.
    pub fn task_project_removed(&self, id: &str) -> Result<bool, StoreError> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE task_id = ?1 AND kind = 'project_removed')",
            [id],
            |row| row.get(0),
        )?)
    }
}

fn publish_cleanup<'a>(
    settings: &SettingsFile,
    revision: &str,
    cleaned: impl IntoIterator<Item = &'a str>,
) -> Result<SettingsSnapshot<Projects>, StoreError> {
    let (saved, _) = settings.edit(revision, |registry: &mut Projects| {
        for project in cleaned {
            registry
                .removed
                .get_mut(project)
                .ok_or(StorageError::SettingsConflict)?
                .cleanup_pending = false;
        }
        Ok(())
    })?;
    Ok(saved)
}

fn preview(
    connection: &Connection,
    snapshot: &SettingsSnapshot<Projects>,
    id: &str,
    live: &impl Fn(&Task, Option<&std::path::Path>) -> bool,
) -> Result<ProjectRemoval, StoreError> {
    let project = snapshot
        .value
        .projects
        .get(id)
        .ok_or(StoreError::PlanningMissing)?;
    let origins: Vec<_> = project
        .repositories
        .iter()
        .map(|repo| &repo.origin)
        .collect();
    let origins = serde_json::to_string(&origins)?;
    let mut query = connection.prepare_cached(&format!(
        "SELECT {TASK_COLUMNS}, version, checkout_path, {BATCH_LIFECYCLE} FROM tasks
         WHERE {PROJECT_TASK} AND (phase NOT IN ('done','cancelled') OR run IS NOT NULL
               OR json_extract(threads, '$.worker') IS NOT NULL
               OR json_extract(threads, '$.reviewer') IS NOT NULL)
         ORDER BY id",
    ))?;
    let mut rows = query.query(params![origins, id])?;
    let mut tasks = Vec::new();
    while let Some(row) = rows.next()? {
        let task = decode_task(row)?;
        let recorded: Option<String> = row.get("checkout_path")?;
        let recorded_path = recorded.as_deref().map(std::path::Path::new);
        if !task.phase().is_terminal() || live(&task, recorded_path) {
            tasks.push(RemovalTask {
                task_id: task.identity().id.clone(),
                version: row.get("version")?,
                label: task.identity().reference.clone(),
            });
        }
    }
    // The earlier locked-checkout transaction wrote the opening immediately
    // before entered_done and the retained close event, without an explicit link.
    let mut query = connection.prepare_cached(&format!(
        "SELECT tasks.id, repository, reference, {PUBLIC_NUMBER}, opened, resolved
         FROM tasks JOIN task_checkout_cleanup ON task_checkout_cleanup.task_id = tasks.id
         JOIN events opening ON opening.sequence = opened
         WHERE {PROJECT_TASK}
           AND NOT EXISTS (SELECT 1 FROM events WHERE task_id = tasks.id AND kind = 'project_removed')
           AND EXISTS (
               SELECT 1 FROM events close
               WHERE close.task_id = tasks.id AND close.kind = 'closed_checkout_retained'
                 AND (
                     (CASE WHEN json_valid(close.detail)
                         THEN json_extract(close.detail, '$.cleanupObligationId') END = opened)
                     OR (close.sequence = opened + 2 AND close.at = opening.at
                         AND EXISTS (SELECT 1 FROM events done
                             WHERE done.sequence = opened + 1 AND done.task_id = tasks.id
                               AND done.kind = 'entered_done' AND done.at = opening.at))
                 )
           )
         ORDER BY opened",
    ))?;
    let mut rows = query.query(params![origins, id])?;
    let mut checkout_cleanups = Vec::new();
    let mut latest_cleanup = None;
    while let Some(row) = rows.next()? {
        let opened: i64 = row.get("opened")?;
        let resolved: Option<i64> = row.get("resolved")?;
        latest_cleanup = latest_cleanup.max(Some(resolved.unwrap_or(opened)));
        if resolved.is_none() {
            let label = match row.get::<_, Option<i64>>("public_number")? {
                Some(number) => numbers::reference(&row.get::<_, String>("repository")?, number),
                None => row.get("reference")?,
            };
            checkout_cleanups.push(RemovalCleanup {
                task_id: row.get("id")?,
                obligation_id: opened,
                label,
            });
        }
    }
    let newest: Option<i64> = connection.query_row(
        "SELECT max(version) FROM planning_record_clocks WHERE project = ?1",
        [id],
        |row| row.get(0),
    )?;
    let digest = hex::encode(Sha256::digest(serde_json::to_vec(&(
        &snapshot.revision,
        id,
        newest,
        &tasks,
        latest_cleanup,
        &checkout_cleanups,
    ))?));
    Ok(ProjectRemoval {
        project: project.clone(),
        digest,
        tasks,
        checkout_cleanups,
    })
}

const PROJECT_TASK: &str = "(repository COLLATE NOCASE IN (SELECT value FROM json_each(?1))
      OR json_extract(report_task, '$.project') = ?2
      OR id IN (SELECT task_id FROM planning_task_sources WHERE project = ?2))";

fn clear_removed_project(
    connection: &Connection,
    project: &str,
    removed: &RemovedProject,
) -> Result<(), StoreError> {
    connection.execute(
        &format!(
            "INSERT INTO events (task_id, at, kind, detail)
             SELECT id, ?3, 'project_removed', ?4 FROM tasks
             WHERE {PROJECT_TASK} AND phase IN ('done','cancelled')
             AND NOT EXISTS (SELECT 1 FROM events WHERE task_id = tasks.id AND kind = 'project_removed')",
        ),
        params![
            serde_json::to_string(&removed.blocked_origins)?,
            project,
            i64::try_from(removed.removed_at_ms).unwrap_or(i64::MAX),
            json!({ "project": project }).to_string(),
        ],
    )?;
    // Project removal is the explicit disposal of its planning history. Delete
    // runway, milestone and sequence dependents first.
    for table in [
        "task_runway_links",
        "lane_runway_history",
        "lane_runway_wakeups",
        "lane_runway_loop",
        "lane_runway_items",
        "lane_runways",
        "milestone_lanes",
        "milestones",
    ] {
        connection.execute(
            &format!("DELETE FROM {table} WHERE project_id = ?1"),
            [project],
        )?;
    }
    for table in [
        "run_papercut_requests",
        "planning_task_sources",
        "planning_items",
        "planning_decisions",
        "planning_lanes",
        "planning_plans",
        "planning_history",
        "planning_record_clocks",
    ] {
        connection.execute(
            &format!("DELETE FROM {table} WHERE project = ?1"),
            [project],
        )?;
    }
    Ok(())
}
