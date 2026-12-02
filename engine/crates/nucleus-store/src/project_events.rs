use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;

use crate::{Projects, SettingsFile, SettingsSnapshot, StorageError, Store, StoreError};

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS project_events (
    sequence INTEGER PRIMARY KEY, project TEXT NOT NULL, at INTEGER NOT NULL,
    action TEXT NOT NULL CHECK (action IN ('archive','restore')),
    actor TEXT NOT NULL, reason TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS project_event_history ON project_events (project, sequence);";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectAction {
    Archive,
    Restore,
}

/// One archive or restore of a project, by a planner thread or the operator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectEvent {
    pub project: String,
    pub action: ProjectAction,
    pub actor: String,
    pub reason: String,
    pub at_ms: u64,
}

/// Who is editing the Projects registry, why and when.
pub struct ProjectAudit<'a> {
    pub actor: &'a str,
    pub reason: &'a str,
    pub at_ms: u64,
}

impl Store {
    /// Publish a Projects registry edit with an event for each archived flag it changes.
    /// Events are written before publication, so a failed event write publishes nothing.
    /// They commit after it, including when the file may have been replaced before a
    /// durability error. A commit that fails then leaves the change without its event.
    ///
    /// # Errors
    /// Returns an error if the edit is stale or invalid, or either store cannot save it.
    pub fn edit_projects(
        &mut self,
        settings: &SettingsFile,
        revision: &str,
        audit: &ProjectAudit<'_>,
        edit: impl FnOnce(&mut Projects) -> Result<(), StorageError>,
    ) -> Result<(SettingsSnapshot<Projects>, bool), StoreError> {
        let tx = self.write_transaction()?;
        let mut recorded = Ok(());
        let published = settings.edit(revision, |registry: &mut Projects| {
            let before = archived(registry);
            edit(registry)?;
            let after = archived(registry);
            recorded = record(&tx, &before, &after, registry, audit);
            if recorded.is_err() {
                return Err(StorageError::SettingsUnavailable);
            }
            Ok(())
        });
        recorded?;
        match published {
            Ok(saved) => {
                tx.commit()?;
                Ok(saved)
            }
            Err(error) => {
                if error.may_have_published() {
                    tx.commit()?;
                }
                Err(error.into())
            }
        }
    }

    /// Read a project's archive and restore events, oldest first.
    ///
    /// # Errors
    /// Returns an error if the events cannot be read.
    pub fn project_events(&self, project: &str) -> Result<Vec<ProjectEvent>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT action, actor, reason, at FROM project_events
             WHERE project = ?1 ORDER BY sequence",
        )?;
        let events = query.query_map([project], |row| row_to_event(project, row))?;
        Ok(events.collect::<Result<_, _>>()?)
    }

    /// Read one archived-state event by its project and committed sequence.
    ///
    /// # Errors
    /// Returns an error if the event cannot be read.
    pub fn project_event(
        &self,
        project: &str,
        sequence: i64,
    ) -> Result<Option<ProjectEvent>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT action, actor, reason, at FROM project_events
             WHERE project = ?1 AND sequence = ?2",
        )?;
        query
            .query_row(params![project, sequence], |row| row_to_event(project, row))
            .optional()
            .map_err(Into::into)
    }
}

fn row_to_event(project: &str, row: &Row<'_>) -> rusqlite::Result<ProjectEvent> {
    Ok(ProjectEvent {
        project: project.into(),
        action: if row.get::<_, String>(0)? == "archive" {
            ProjectAction::Archive
        } else {
            ProjectAction::Restore
        },
        actor: row.get(1)?,
        reason: row.get(2)?,
        at_ms: u64::try_from(row.get::<_, i64>(3)?).unwrap_or_default(),
    })
}

fn archived(registry: &Projects) -> BTreeSet<String> {
    registry
        .projects
        .iter()
        .filter(|(_, project)| project.archived)
        .map(|(id, _)| id.clone())
        .collect()
}

/// A removed project leaves the registry without being restored.
fn record(
    connection: &Connection,
    before: &BTreeSet<String>,
    after: &BTreeSet<String>,
    registry: &mut Projects,
    audit: &ProjectAudit<'_>,
) -> rusqlite::Result<()> {
    let restored = before
        .difference(after)
        .filter(|id| registry.projects.contains_key(*id))
        .map(|id| (id.clone(), "restore"));
    let transitions: Vec<_> = after
        .difference(before)
        .map(|id| (id.clone(), "archive"))
        .chain(restored)
        .collect();
    for (project, action) in transitions {
        connection.execute(
            "INSERT INTO project_events (project, at, action, actor, reason)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                project,
                i64::try_from(audit.at_ms).unwrap_or(i64::MAX),
                action,
                audit.actor,
                audit.reason,
            ],
        )?;
        if let Some(entry) = registry.projects.get_mut(&project) {
            entry.archive_event = (action == "archive").then(|| connection.last_insert_rowid());
        }
    }
    Ok(())
}
